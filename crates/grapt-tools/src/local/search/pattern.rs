//! Glob patterns for search scopes and exclusions, compiled once per search.

/// Longest pattern accepted, in bytes.
const PATTERN_BYTES: usize = 256;
/// Most alternatives one pattern's `{a,b}` braces may expand to.
const ALTERNATIVES: usize = 32;
/// Deepest brace nesting a pattern may use.
const BRACE_DEPTH: usize = 4;

/// A glob refused before any traversal, naming the rule it broke.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "glob {pattern:?} must be a relative pattern of at most {PATTERN_BYTES} bytes using *, ?, \
     [...] classes, {{a,b}} alternatives (at most {ALTERNATIVES}) or whole-component **{}",
    .class.as_ref().map(|class| format!(": {class}")).unwrap_or_default()
)]
pub struct GlobError {
    pattern: String,
    class: Option<ClassError>,
}

/// A `[...]` class that cannot match as written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClassError {
    #[error("class in {0:?} is not closed")]
    Unclosed(String),
    #[error("class range {start}-{end} is descending")]
    Descending { start: char, end: char },
}

pub fn validate_glob(pattern: &str) -> Result<(), GlobError> {
    Glob::new(pattern).map(drop)
}

/// A validated, compiled glob, built once per search: `*` and `?` within one
/// path component, whole-component `**`, `[...]` classes (`!` or `^`
/// negates, `a-z` ranges, a leading `]` is literal) and nested `{a,b}`
/// alternatives. Matching is by character, so `?` takes one non-ASCII
/// character whole.
pub(super) struct Glob {
    alternatives: Vec<Vec<Part>>,
}

#[derive(Debug, Clone, PartialEq)]
enum Part {
    Recursive,
    Name(Vec<Token>),
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Any,
    Star,
    Char(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl Glob {
    pub(super) fn new(pattern: &str) -> Result<Self, GlobError> {
        let refused = || GlobError {
            pattern: pattern.to_owned(),
            class: None,
        };
        if pattern.is_empty()
            || pattern.len() > PATTERN_BYTES
            || pattern.contains(['\\', ':', '\0'])
        {
            return Err(refused());
        }
        let alternatives = expand(pattern)
            .ok_or_else(refused)?
            .iter()
            .map(|alternative| {
                if alternative.starts_with('/') {
                    return None;
                }
                alternative
                    .split('/')
                    .map(|part| match part {
                        "" | "." | ".." => None,
                        "**" => Some(Ok(Part::Recursive)),
                        _ if part.contains("**") => None,
                        _ => Some(tokens(part).map(Part::Name)),
                    })
                    .collect::<Option<Result<Vec<_>, ClassError>>>()
            })
            .collect::<Option<Result<Vec<_>, ClassError>>>()
            .ok_or_else(refused)?
            .map_err(|class| GlobError {
                class: Some(class),
                ..refused()
            })?;
        Ok(Self { alternatives })
    }

    pub(super) fn matches(&self, path: &str) -> bool {
        let names: Vec<&str> = path.split('/').collect();
        self.alternatives
            .iter()
            .any(|parts| matches_parts(parts, &names))
    }

    /// A directory must match a nonterminal prefix, or a terminal `**`.
    /// Thus *.rs never walks target/ just to discover nothing matches.
    pub(super) fn may_descend(&self, directory: &str) -> bool {
        let names: Vec<&str> = directory.split('/').collect();
        self.alternatives.iter().any(|parts| {
            (1..parts.len()).any(|end| matches_parts(&parts[..end], &names))
                || (parts.last() == Some(&Part::Recursive) && matches_parts(parts, &names))
        })
    }
}

/// The tokens of one path component; an unclosed class or a descending
/// range is refused by name rather than read as matching nothing.
fn tokens(part: &str) -> Result<Vec<Token>, ClassError> {
    let unclosed = || ClassError::Unclosed(part.to_owned());
    let mut characters = part.chars().peekable();
    let mut tokens = Vec::new();
    while let Some(character) = characters.next() {
        tokens.push(match character {
            '*' if tokens.last() == Some(&Token::Star) => continue,
            '*' => Token::Star,
            '?' => Token::Any,
            '[' => {
                let negated = characters
                    .next_if(|next| matches!(next, '!' | '^'))
                    .is_some();
                let mut ranges = Vec::new();
                let mut first = true;
                loop {
                    let start = characters.next().ok_or_else(unclosed)?;
                    if start == ']' && !first {
                        break;
                    }
                    first = false;
                    let end = match characters.peek() {
                        Some('-') => {
                            characters.next();
                            match characters.next().ok_or_else(unclosed)? {
                                ']' => {
                                    ranges.push((start, start));
                                    ranges.push(('-', '-'));
                                    break;
                                }
                                end => end,
                            }
                        }
                        _ => start,
                    };
                    if end < start {
                        return Err(ClassError::Descending { start, end });
                    }
                    ranges.push((start, end));
                }
                Token::Class { negated, ranges }
            }
            literal => Token::Char(literal),
        });
    }
    Ok(tokens)
}

fn matches_name(tokens: &[Token], name: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let mut previous = vec![false; name.len() + 1];
    previous[0] = true;
    for token in tokens {
        let mut next = vec![false; name.len() + 1];
        if *token == Token::Star {
            next[0] = previous[0];
        }
        for (index, character) in name.iter().enumerate() {
            next[index + 1] = match token {
                Token::Star => previous[index + 1] || next[index],
                Token::Any => previous[index],
                Token::Char(expected) => previous[index] && expected == character,
                Token::Class { negated, ranges } => {
                    previous[index]
                        && (ranges
                            .iter()
                            .any(|(low, high)| (low..=high).contains(&character))
                            != *negated)
                }
            };
        }
        previous = next;
    }
    previous[name.len()]
}

fn matches_parts(parts: &[Part], names: &[&str]) -> bool {
    let mut previous = vec![false; names.len() + 1];
    previous[0] = true;
    for part in parts {
        let mut next = vec![false; names.len() + 1];
        if *part == Part::Recursive {
            next[0] = previous[0];
        }
        for (index, name) in names.iter().enumerate() {
            next[index + 1] = match part {
                Part::Recursive => previous[index + 1] || next[index],
                Part::Name(tokens) => previous[index] && matches_name(tokens, name),
            };
        }
        previous = next;
    }
    previous[names.len()]
}

/// Every brace-free alternative of `pattern`, or `None` when its braces or
/// classes are unbalanced, a class names `/`, or the expansion is too large.
fn expand(pattern: &str) -> Option<Vec<String>> {
    let characters: Vec<char> = pattern.chars().collect();
    let mut position = 0;
    let alternatives = sequence(&characters, &mut position, 0)?;
    (position == characters.len()).then_some(alternatives)
}

fn sequence(characters: &[char], position: &mut usize, depth: usize) -> Option<Vec<String>> {
    let mut alternatives = vec![String::new()];
    while let Some(&character) = characters.get(*position) {
        match character {
            ',' | '}' if depth > 0 => break,
            '}' => return None,
            '{' => {
                if depth >= BRACE_DEPTH {
                    return None;
                }
                *position += 1;
                let mut options = Vec::new();
                loop {
                    options.extend(sequence(characters, position, depth + 1)?);
                    match characters.get(*position) {
                        Some(',') => *position += 1,
                        Some('}') => {
                            *position += 1;
                            break;
                        }
                        _ => return None,
                    }
                }
                if alternatives.len().checked_mul(options.len())? > ALTERNATIVES {
                    return None;
                }
                alternatives = alternatives
                    .iter()
                    .flat_map(|prefix| {
                        options
                            .iter()
                            .map(move |option| format!("{prefix}{option}"))
                    })
                    .collect();
                continue;
            }
            '[' => {
                // A class is copied whole; `]` first (after any negation) is literal.
                let start = *position;
                *position += 1;
                if matches!(characters.get(*position), Some('!' | '^')) {
                    *position += 1;
                }
                if characters.get(*position) == Some(&']') {
                    *position += 1;
                }
                while characters.get(*position)? != &']' {
                    if characters[*position] == '/' {
                        return None;
                    }
                    *position += 1;
                }
                let class: String = characters[start..=*position].iter().collect();
                for alternative in &mut alternatives {
                    alternative.push_str(&class);
                }
            }
            ']' => return None,
            _ => {
                for alternative in &mut alternatives {
                    alternative.push(character);
                }
            }
        }
        *position += 1;
    }
    Some(alternatives)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob(pattern: &str) -> Glob {
        Glob::new(pattern).unwrap_or_else(|error| panic!("{pattern}: {error}"))
    }

    #[test]
    fn glob_component_and_recursive_semantics() {
        for (pattern, path, expected) in [
            ("**/*.rs", "lib.rs", true),
            ("**/*.rs", "src/lib.rs", true),
            ("*.rs", "src/lib.rs", false),
            ("src/?.rs", "src/é.rs", true),
            ("src/**/x.rs", "src/a/b/x.rs", true),
            ("src/**/x.rs", "src/x.rs", true),
            ("src/**/x.rs", "other/x.rs", false),
            // Nested and path-spanning brace alternatives.
            ("**/*.{ts,tsx}", "src/app.tsx", true),
            ("**/*.{ts,tsx}", "src/app.ts", true),
            ("**/*.{ts,tsx}", "src/app.js", false),
            ("{src,lib}/**/*.rs", "lib/a/b.rs", true),
            ("{src,lib}/**/*.rs", "tests/b.rs", false),
            ("*.{r{s,on},toml}", "a.ron", true),
            ("*.{r{s,on},toml}", "a.rs", true),
            ("*.{r{s,on},toml}", "a.toml", true),
            ("*.{r{s,on},toml}", "a.r", false),
            ("{a/b,c}.rs", "a/b.rs", true),
            ("x{,.bak}", "x", true),
            // Classes, negated classes and ranges.
            ("src/[A-Z]*.rs", "src/Main.rs", true),
            ("src/[A-Z]*.rs", "src/main.rs", false),
            ("[!.]*", "visible", true),
            ("[!.]*", ".hidden", false),
            ("[^.]*", ".hidden", false),
            ("[]x].md", "].md", true),
            ("[{]x", "{x", true),
            // A class never spans a separator.
            ("a?b", "a/b", false),
        ] {
            assert_eq!(
                glob(pattern).matches(path),
                expected,
                "{pattern} against {path}"
            );
        }
    }

    #[test]
    fn malformed_or_unbounded_globs_are_refused_by_name() {
        let many = "{a,b}{c,d}{e,f}{g,h}{i,j}{k,l}";
        for pattern in [
            "",
            "/abs",
            "a\\b",
            "c:/x",
            "a//b",
            "./a",
            "../a",
            "a**",
            "{a,b",
            "a,b}",
            "[ab",
            "a]",
            "[a/b]",
            "{{{{{a}}}}}",
            many,
            "[z-a]",
            "[!z-a]",
            "x[^9-0]",
        ] {
            assert!(Glob::new(pattern).is_err(), "{pattern:?} must be refused");
        }
        for pattern in ["[z-a]", "[!z-a]"] {
            let refused = Glob::new(pattern).err().map(|error| error.class);
            let descending = ClassError::Descending {
                start: 'z',
                end: 'a',
            };
            assert_eq!(refused, Some(Some(descending)), "{pattern}");
        }
        for (pattern, path) in [
            ("[a-z]", "m"),
            ("[!a-z]", "M"),
            ("[α-ω]", "β"),
            ("[a-]", "-"),
        ] {
            assert!(glob(pattern).matches(path), "{pattern} against {path}");
        }
        assert!(Glob::new("a,b").is_ok(), "a top-level comma is a literal");
        assert!(
            Glob::new("{{{{a}}}}").is_ok(),
            "four nested levels are allowed"
        );
    }

    #[test]
    fn descent_follows_every_alternative_and_skips_the_rest() {
        let braced = glob("{src,lib}/**/*.rs");
        assert!(braced.may_descend("src") && braced.may_descend("lib"));
        assert!(!braced.may_descend("target"));
        assert!(!glob("*.rs").may_descend("target"));
        assert!(glob("**").may_descend("target"));
    }
}
