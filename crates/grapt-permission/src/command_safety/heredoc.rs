//! POSIX here-documents: what a `<<WORD` operator opens and where its body
//! ends. Shells differ at the edges, so every form two of them could end at
//! different lines is refused rather than guessed.

/// One here-document's text, as the command it is redirected into reads it.
#[derive(Debug, Clone, Default)]
pub(super) struct Heredoc {
    /// Its place among the here-documents of one text.
    pub id: usize,
    pub body: String,
    /// Part of the body is a command's output.
    pub dynamic: bool,
}

/// A `<<WORD` whose body starts after the current line.
#[derive(Debug)]
pub(super) struct Opener {
    pub id: usize,
    /// Any quoting in the delimiter keeps the whole body literal.
    pub quoted: bool,
    delimiter: Vec<char>,
    /// `<<-` drops leading tabs, never spaces.
    strip_tabs: bool,
    /// `$'EOF'` ends at `EOF` in bash and at `$EOF` in dash.
    dollar_quoted: bool,
}

/// Here-documents of one text that may include a `$'EOF'` delimiter.
const MAX_DOLLAR_QUOTED: usize = 16;

impl Opener {
    /// The opener whose delimiter was `written` and reads as `delimiter`, or
    /// `None` when shells could disagree about it.
    pub fn new(
        id: usize,
        strip_tabs: bool,
        written: &[char],
        delimiter: &str,
        quoted: bool,
    ) -> Option<Self> {
        // A joined line is no quoting, and a backslash left in the word was
        // kept by one reading only.
        if delimiter.is_empty() || delimiter.contains(['\\', '\n', '\t']) || written.contains(&'\n')
        {
            return None;
        }
        let dollar_quoted = written
            .windows(2)
            .any(|pair| pair[0] == '$' && matches!(pair[1], '\'' | '"'));
        // Each of these looks through the rest of the text.
        if dollar_quoted && id >= MAX_DOLLAR_QUOTED {
            return None;
        }
        Some(Self {
            id,
            quoted,
            delimiter: delimiter.chars().collect(),
            strip_tabs,
            dollar_quoted,
        })
    }

    /// The body that starts at `start` and the position after its closing
    /// line, or `None` when it has none every shell agrees on.
    pub fn body<'a>(&self, text: &'a [char], start: usize) -> Option<(&'a [char], usize)> {
        let mut at = start;
        let mut continued = false;
        while at < text.len() {
            let end = line_end(text, at);
            let mut line = &text[at..end];
            while let ['\t', rest @ ..] = line {
                if !self.strip_tabs {
                    break;
                }
                line = rest;
            }
            let next = (end + 1).min(text.len());
            let ends = line == self.delimiter;
            if ends && !continued {
                return (!self.dollar_quoted || !self.closes_later(text, next))
                    .then_some((&text[start..at], next));
            }
            let escapes = line.iter().rev().take_while(|c| **c == '\\').count();
            let joins = !self.quoted && escapes % 2 == 1;
            // The next line, joined to this one, could spell the delimiter.
            let splits = joins && self.delimiter.starts_with(&line[..line.len() - 1]);
            let carriage = line
                .strip_suffix(&['\r'])
                .is_some_and(|line| line == self.delimiter);
            if ends || splits || carriage {
                return None;
            }
            continued = joins;
            at = next;
        }
        None
    }

    fn closes_later(&self, text: &[char], from: usize) -> bool {
        text[from..].split(|c| *c == '\n').any(|line| {
            line.iter()
                .rposition(|c| *c == '$')
                .is_some_and(|at| line[at + 1..].starts_with(&self.delimiter))
        })
    }
}

fn line_end(text: &[char], from: usize) -> usize {
    text[from..]
        .iter()
        .position(|c| *c == '\n')
        .map_or(text.len(), |at| from + at)
}

/// What `<<` means where a parenthesis was just opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shift {
    /// Command text: it opens a here-document.
    Heredoc,
    /// Arithmetic: it shifts bits.
    Operator,
    /// Shells disagree, or the end of the arithmetic is not plain to see.
    Unknown,
}

/// How far the end of an arithmetic expansion is looked for.
const MAX_ARITHMETIC: usize = 4096;

impl Shift {
    /// The meaning inside `$((`, given the text after both parentheses. It is
    /// arithmetic only when `))` closes it.
    pub fn in_arithmetic(text: &[char]) -> Self {
        let mut open = 2_usize;
        for (at, ch) in text.iter().take(MAX_ARITHMETIC).enumerate() {
            match ch {
                '(' => open += 1,
                ')' if open == 2 => {
                    return if text.get(at + 1) == Some(&')') {
                        Self::Operator
                    } else {
                        Self::Unknown
                    };
                }
                ')' => open -= 1,
                '\'' | '"' | '`' | '\\' | '\n' | ';' => return Self::Unknown,
                _ => {}
            }
        }
        Self::Unknown
    }
}

/// Whether a word leaves a `[` open, as `a[1<<2]=3` and `$[1<<2]` do: bash
/// reads up to its `]` as arithmetic, where `<<` shifts bits.
pub(super) fn opens_subscript(word: &str) -> bool {
    !matches!(word, "[" | "[[")
        && word
            .rfind('[')
            .is_some_and(|open| !word[open..].contains(']'))
}
