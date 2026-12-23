//! Windows shell switches whose command text needs another lexer pass.
use super::{join, Analyzer, Danger, Word};

impl Analyzer {
    /// These forms re-expand input or choose a command boundary not modelled
    /// here. Keep visible restrictions, but never let a partial reading, or a
    /// milder danger inside it, answer for the whole expression.
    pub(super) fn launch(&mut self, args: &[Word], depth: usize) -> Option<Danger> {
        self.incomplete();
        self.note_removal(true);
        if args.iter().any(|word| is(word, &["runas"])) {
            return Some(Danger::Privilege);
        }
        self.script(args, depth).or(Some(Danger::Opaque))
    }

    /// A cmd `if` or `for` always asks. Looking for removals, only the commands
    /// it runs count: an `if` branch on the same line is read here, and
    /// a parenthesized one, or a `for` body, is a command of its own.
    pub(super) fn control(
        &mut self,
        name: &str,
        args: &[Word],
        piped: bool,
        depth: usize,
    ) -> Option<Danger> {
        // `for /f` can run its set.
        let runs_set = name == "for" && args.iter().any(|word| is(word, &["/f"]));
        if self.removal.is_none() || runs_set {
            return self.opaque();
        }
        if name == "if" {
            // A POSIX `if` runs its first words; cmd compares a variable there.
            let variable = |word: &Word| word.text.len() > 1 && word.text.starts_with(['%', '!']);
            if !args.first().is_some_and(variable) {
                self.words(args, piped, depth + 1);
            }
            for branch in if_branches(args) {
                self.words(branch, piped, depth + 1);
            }
        }
        None
    }

    pub(super) fn script(&mut self, words: &[Word], depth: usize) -> Option<Danger> {
        if words.iter().any(|word| word.dynamic) {
            return Some(Danger::PipedScript);
        }
        self.text(&join(words), depth + 1)
    }

    pub(super) fn cmd(&mut self, args: &[Word], piped: bool, depth: usize) -> Option<Danger> {
        for (index, word) in args.iter().enumerate() {
            let mut rest = word.text.as_str();
            if !rest.starts_with('/') {
                return self.script(&args[index..], depth);
            }
            while let Some(switch) = rest.strip_prefix('/') {
                let Some(letter) = switch.chars().next() else {
                    return self.opaque();
                };
                let tail = &switch[letter.len_utf8()..];
                if matches!(letter.to_ascii_lowercase(), 'c' | 'k' | 'r') {
                    // /cCOMMAND and /d/cCOMMAND are accepted without spaces.
                    let mut script = Vec::new();
                    if !tail.is_empty() {
                        script.push(Word {
                            text: tail.to_owned(),
                            dynamic: word.dynamic,
                        });
                    }
                    script.extend_from_slice(&args[index + 1..]);
                    return self.script(&script, depth);
                }
                let end = switch.find('/').unwrap_or(switch.len());
                let option = switch[..end].to_ascii_lowercase();
                if !matches!(
                    option.as_str(),
                    "d" | "s"
                        | "q"
                        | "a"
                        | "u"
                        | "e:on"
                        | "e:off"
                        | "f:on"
                        | "f:off"
                        | "v:on"
                        | "v:off"
                ) {
                    return self.opaque();
                }
                // Enabled expansion and startup processing are not literal argv.
                if matches!(option.as_str(), "v:on" | "e:on") {
                    self.incomplete();
                }
                rest = &switch[end..];
            }
        }
        piped.then_some(Danger::PipedScript)
    }
}

fn is(word: &Word, names: &[&str]) -> bool {
    names
        .iter()
        .any(|name| word.text.eq_ignore_ascii_case(name))
}

/// What cmd could run after an `if` condition; empty when it follows in
/// parentheses. `a==` leaves open whether its other side is the next word or
/// was an empty string, so both readings are returned.
fn if_branches(args: &[Word]) -> Vec<&[Word]> {
    let start = args
        .iter()
        .take_while(|word| is(word, &["/i", "not"]))
        .count();
    let condition = &args[start..];
    let operands = match condition {
        [test, ..] if is(test, &["exist", "errorlevel", "defined", "cmdextversion"]) => 2..=2,
        [left, ..] if left.text.ends_with("==") => 1..=2,
        [left, ..] if left.text.contains("==") => 1..=1,
        [_, operator, ..] if is(operator, &["==", "equ", "neq", "lss", "leq", "gtr", "geq"]) => {
            2..=3
        }
        _ => 2..=2,
    };
    operands.filter_map(|end| condition.get(end..)).collect()
}

/// Whether `words` open a cmd `for` whose parenthesized names come next.
pub(super) fn set_follows(words: &[Word]) -> bool {
    matches!(words, [name, args @ .., last] if is(name, &["for"]) && is(last, &["in"])
        && control_flow("for", args)
        && !args.iter().any(|word| is(word, &["/f"])))
}

/// A set of file patterns, which cannot name a program.
pub(super) fn is_pattern_set(words: &[Word]) -> bool {
    words
        .first()
        .is_some_and(|word| word.text.contains(['*', '?']))
}

/// cmd conditions and loops choose a command after runtime-only input.
/// POSIX control words retain their existing lexer traversal.
pub(super) fn control_flow(name: &str, args: &[Word]) -> bool {
    match name {
        "if" => {
            args.iter().any(|word| {
                matches!(
                    word.text.to_ascii_lowercase().as_str(),
                    "exist"
                        | "errorlevel"
                        | "defined"
                        | "/i"
                        | "not"
                        | "equ"
                        | "neq"
                        | "lss"
                        | "leq"
                        | "gtr"
                        | "geq"
                ) || ["exist", "errorlevel", "defined", "cmdextversion", "not"]
                    .iter()
                    .any(|keyword| word.text.to_ascii_lowercase().starts_with(keyword))
                    || word.text.contains("==")
            }) || args.first().is_some_and(|word| word.text.starts_with('%'))
        }
        "for" => args
            .first()
            .is_some_and(|word| word.text.starts_with(['/', '%'])),
        _ => false,
    }
}

/// cmd accepts punctuation next to internal command names without a space.
/// The general path/argv lexer cannot certify that boundary as a literal path.
pub(super) fn attached_command(word: &str) -> bool {
    let lower = word.trim_start_matches('@').to_ascii_lowercase();
    if lower.is_empty() && word.starts_with('@') {
        return true;
    }
    [
        "cmd", "cmd.exe", "call", "start", "if", "for", "rd", "rmdir", "del", "erase", "move",
        "ren", "rename",
    ]
    .iter()
    .any(|name| {
        lower.strip_prefix(name).is_some_and(|tail| {
            !matches!(tail, ".exe" | ".cmd" | ".bat" | ".com")
                && tail.starts_with(['/', '.', ':', '=', ',', ';'])
        })
    })
}

/// One literal cmd command, without expansion, redirection or sibling effects.
/// This is used only to prepare an explicitly approved native executable;
/// compound/ambiguous source must retain its ordinary shell execution path.
///
/// Returns its words after quote removal, to recognize the command, and the
/// text after its program name as written, to start it. Programs split and
/// expand that text by rules of their own, so the words cannot replace it.
pub fn literal_windows_command(source: &str) -> Option<(Vec<String>, &str)> {
    if source.len() > 65536
        || source.contains(['^', '%', '!', '\r', '\n'])
        || source.contains("\\\"")
        || !source.matches('"').count().is_multiple_of(2)
    {
        return None;
    }
    let mut quoted = false;
    for character in source.chars() {
        if character == '"' {
            quoted = !quoted;
        } else if character.is_control() && character != '\t'
            || !quoted && "&|<>(){};".contains(character)
        {
            return None;
        }
    }
    // cmd.exe separates words of its own commands at `,` and `=` too, but hands
    // a program its command line whole. Programs split only at blanks.
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut tail = "";
    let mut characters = source.char_indices().peekable();
    while let Some((at, character)) = characters.next() {
        match character {
            '"' if quoted && characters.peek().is_some_and(|(_, next)| *next == '"') => {
                return None
            }
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            ' ' | '\t' if !quoted => {
                if words.is_empty() && word.is_some() {
                    tail = source.split_at(at).1.trim_matches([' ', '\t']);
                }
                words.extend(word.take());
            }
            _ => word.get_or_insert_default().push(character),
        }
    }
    words.extend(word);
    (!words.is_empty()).then_some((words, tail))
}
