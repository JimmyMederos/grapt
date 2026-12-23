//! A conservative word splitter for POSIX shells, PowerShell and cmd.
//!
//! It is not a shell parser: it finds the simple commands a text could run,
//! with their words after quote removal, the files their redirections write,
//! and whether their input is piped. Command substitutions, subshells and
//! script blocks become commands of their own, so nesting cannot hide one.
//! Each dialect quotes and escapes differently; the caller lexes every text
//! once per dialect and treats any reading as a command that may run.

/// The quoting and escaping rules a text is read with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialect {
    Posix,
    PowerShell,
    Cmd,
}

/// One word after quote removal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Word {
    pub text: String,
    /// Part of the word is produced at run time (`$(...)`, `<(...)`, backticks).
    pub dynamic: bool,
}

fn is_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Word {
    /// Whether part of the word is known only at run time: a substitution, a
    /// brace expansion, a PowerShell splat, or a shell or cmd variable.
    pub(super) fn unread(&self) -> bool {
        let variable = |after: &str| after.starts_with(|c| is_name(c) || "{(@*".contains(c));
        let splat = |name: &str| !name.is_empty() && name.chars().all(|c| is_name(c) || c == ':');
        self.dynamic
            || self.text.split('$').skip(1).any(variable)
            || self.text.strip_prefix('@').is_some_and(splat)
            || self.cmd_variable()
    }

    /// `%NAME%` or `!NAME!`, also cut (`%NAME:~0,1%`) or edited (`%NAME:a=b%`).
    pub(super) fn cmd_variable(&self) -> bool {
        ['%', '!'].into_iter().any(|mark| {
            let mut parts = self.text.split(mark).skip(1).peekable();
            std::iter::from_fn(|| parts.next().filter(|_| parts.peek().is_some())).any(|part| {
                let (name, change) = part.split_once(':').unwrap_or((part, "~"));
                !name.is_empty()
                    && name.chars().all(is_name)
                    && (change.starts_with('~') || change.contains('='))
            })
        })
    }
}

/// One simple command.
#[derive(Debug, Clone, Default)]
pub(super) struct Command {
    pub words: Vec<Word>,
    /// Files its output redirections write.
    pub writes: Vec<Word>,
    /// Its standard input is the previous command's output.
    pub piped: bool,
    pub redirected_input: bool,
    pub uncertain: bool,
    /// Opened by a `(` straight after the previous command's words.
    pub argument_group: bool,
}

impl Command {
    /// Whether the last word is the left side of a cmd `if A==B`.
    fn compares(&self) -> bool {
        let is = |word: &Word, names: &[&str]| {
            let text = word.text.trim_start_matches('@');
            names.iter().any(|name| text.eq_ignore_ascii_case(name))
        };
        let mut before = self.words.iter().rev().skip(1);
        before
            .find(|word| !is(word, &["/i", "not"]))
            .is_some_and(|word| is(word, &["if"]))
    }
}

/// Lexing gave up: the text nests deeper than any reading is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TooDeep;

const MAX_NESTING: usize = 32;

pub(super) fn lex(text: &str, dialect: Dialect) -> Result<Vec<Command>, TooDeep> {
    let mut lexer = Lexer {
        chars: text.chars().collect(),
        at: 0,
        dialect,
        out: Vec::new(),
        argument_group: false,
    };
    lexer.sequence(None, 0)?;
    Ok(lexer.out)
}

/// Where the unfinished end of typed input starts: after the last line end
/// that every dialect reads as ending a command line, not escaped, quoted or
/// commented away. A line continued by an escape or an open quote stays
/// unfinished, so it is read joined to the input that completes it.
pub(super) fn unfinished_start(text: &str) -> usize {
    let mut scans = [Dialect::Posix, Dialect::PowerShell, Dialect::Cmd].map(LineScan::new);
    let mut start = 0;
    let mut previous = None;
    for (at, ch) in text.char_indices() {
        let mut ends = true;
        for scan in &mut scans {
            ends &= scan.step(ch, previous);
        }
        if ends {
            start = at + ch.len_utf8();
        }
        previous = Some(ch);
    }
    start
}

/// One dialect's quote, escape and comment state across typed input.
struct LineScan {
    dialect: Dialect,
    quote: Option<char>,
    ansi_quote: bool,
    escaped: bool,
    comment: bool,
}

impl LineScan {
    fn new(dialect: Dialect) -> Self {
        Self {
            dialect,
            quote: None,
            ansi_quote: false,
            escaped: false,
            comment: false,
        }
    }

    /// Whether `ch` ends a command line.
    fn step(&mut self, ch: char, previous: Option<char>) -> bool {
        let line_end = matches!(ch, '\n' | '\r');
        if std::mem::take(&mut self.escaped) {
            return false;
        }
        if self.comment {
            self.comment = !line_end;
            return line_end;
        }
        let escape = match self.dialect {
            Dialect::Posix => '\\',
            Dialect::PowerShell => '`',
            Dialect::Cmd => '^',
        };
        match self.quote {
            // cmd quotes end with the line.
            Some(_) if line_end && self.dialect == Dialect::Cmd => {
                self.quote = None;
                true
            }
            Some(quote) => {
                if ch == quote {
                    self.quote = None;
                    self.ansi_quote = false;
                } else if ch == escape
                    && (quote == '"' || self.ansi_quote)
                    && self.dialect != Dialect::Cmd
                {
                    self.escaped = true;
                }
                false
            }
            None if ch == escape => {
                self.escaped = true;
                false
            }
            None if ch == '"' || (ch == '\'' && self.dialect != Dialect::Cmd) => {
                self.quote = Some(ch);
                self.ansi_quote =
                    ch == '\'' && self.dialect == Dialect::Posix && previous == Some('$');
                false
            }
            None if ch == '#'
                && self.dialect != Dialect::Cmd
                && previous.is_none_or(|before| " \t\n\r;|&(".contains(before)) =>
            {
                self.comment = true;
                false
            }
            None => line_end,
        }
    }
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
    dialect: Dialect,
    out: Vec<Command>,
    argument_group: bool,
}

/// The command being assembled at one nesting level.
#[derive(Default)]
struct Pending {
    command: Command,
    word: Word,
    started: bool,
    quoted_or_escaped: bool,
}

impl Pending {
    fn end_word(&mut self) {
        if self.started {
            self.command.words.push(std::mem::take(&mut self.word));
            self.started = false;
            self.quoted_or_escaped = false;
        }
    }

    fn push(&mut self, ch: char) {
        self.word.text.push(ch);
        self.started = true;
    }
}

impl Lexer {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    fn finish(&mut self, pending: &mut Pending, piped_next: bool) {
        pending.end_word();
        let command = std::mem::take(&mut pending.command);
        if !command.words.is_empty() || !command.writes.is_empty() || command.uncertain {
            self.out.push(command);
        }
        pending.command.piped = piped_next;
    }

    /// Lex commands until `close` (or the end), appending them to `out`.
    fn sequence(&mut self, close: Option<char>, depth: usize) -> Result<(), TooDeep> {
        if depth > MAX_NESTING {
            return Err(TooDeep);
        }
        let mut pending = Pending::default();
        pending.command.argument_group = std::mem::take(&mut self.argument_group);
        while let Some(ch) = self.peek(0) {
            if Some(ch) == close && !self.brace_is_text(ch, &pending) {
                self.at += 1;
                break;
            }
            self.sequence_char(ch, &mut pending, depth)?;
        }
        self.finish(&mut pending, false);
        Ok(())
    }

    fn sequence_char(
        &mut self,
        ch: char,
        pending: &mut Pending,
        depth: usize,
    ) -> Result<(), TooDeep> {
        match ch {
            ',' | '=' | ';' if self.dialect == Dialect::Cmd => {
                self.at += 1;
                pending.end_word();
                // Only here is `==` an operator; elsewhere it separates words.
                if ch == '=' && self.peek(0) == Some('=') && pending.command.compares() {
                    self.at += 1;
                    pending.command.words.push(Word {
                        text: "==".to_owned(),
                        dynamic: false,
                    });
                }
            }
            ' ' | '\t' => {
                self.at += 1;
                pending.end_word();
            }
            // Enter, Ctrl-C and Ctrl-D end a line typed into a terminal.
            '\n' | '\r' | '\u{3}' | '\u{4}' | ';' => {
                self.at += 1;
                self.finish(pending, false);
            }
            '|' => self.lex_pipe(pending),
            '&' if self.peek(1) == Some('>') && self.dialect == Dialect::Posix => {
                self.at += 1;
                pending.end_word();
                self.redirect(pending, depth)?;
            }
            '&' => {
                self.at += 1;
                if self.peek(0) == Some('&') {
                    self.at += 1;
                }
                self.finish(pending, false);
            }
            '>' => self.lex_output_redirect(pending, depth)?,
            '<' if self.peek(1) == Some('(') && self.dialect == Dialect::Posix => {
                self.at += 2;
                self.nested(pending, ')', depth)?;
            }
            '<' if self.dialect != Dialect::PowerShell => self.input_redirect(pending, depth)?,
            '<' => {
                self.at += 1;
                pending.end_word();
            }
            '{' | '}' if self.brace_is_text(ch, pending) => self.word_char(pending, depth)?,
            '(' | '{' => {
                self.at += 1;
                pending.end_word();
                self.argument_group = ch == '(' && !pending.command.words.is_empty();
                self.finish(pending, false);
                self.sequence(Some(if ch == '(' { ')' } else { '}' }), depth + 1)?;
            }
            ')' | '}' => {
                self.at += 1;
                self.finish(pending, false);
            }
            '#' if !pending.started && self.dialect != Dialect::Cmd => self.skip_comment(),
            _ => self.word_char(pending, depth)?,
        }
        Ok(())
    }

    fn lex_pipe(&mut self, pending: &mut Pending) {
        self.at += 1;
        let piped = match self.peek(0) {
            Some('|') => {
                self.at += 1;
                false
            }
            Some('&') => {
                self.at += 1;
                true
            }
            _ => true,
        };
        self.finish(pending, piped);
    }

    fn lex_output_redirect(&mut self, pending: &mut Pending, depth: usize) -> Result<(), TooDeep> {
        self.end_before_redirect(pending);
        self.redirect(pending, depth)
    }

    fn end_before_redirect(&self, pending: &mut Pending) {
        // Only unquoted stream numbers are adjacent descriptor prefixes.
        if pending.started
            && !pending.quoted_or_escaped
            && pending
                .word
                .text
                .chars()
                .all(|c| c.is_ascii_digit() || (c == '*' && self.dialect == Dialect::PowerShell))
        {
            pending.word = Word::default();
            pending.started = false;
        }
        pending.end_word();
    }

    fn input_redirect(&mut self, pending: &mut Pending, depth: usize) -> Result<(), TooDeep> {
        self.end_before_redirect(pending);
        self.at += 1;
        pending.command.redirected_input = true;
        let write = self.peek(0) == Some('>');
        if self.peek(0) == Some('<') {
            self.at += 1;
            if self.peek(0) == Some('<') {
                self.at += 1;
            } else {
                pending.command.uncertain = true;
                if self.peek(0) == Some('-') {
                    self.at += 1;
                }
            }
        } else if write || self.peek(0) == Some('&') {
            self.at += 1;
        }
        let target = self.redirection_target(depth)?;
        pending.command.uncertain |= !target.started || target.command.uncertain;
        if write {
            pending.command.writes.push(target.word);
        }
        Ok(())
    }

    fn skip_comment(&mut self) {
        if self.dialect == Dialect::PowerShell && self.at > 0 && self.chars[self.at - 1] == '<' {
            self.skip_block_comment();
        } else {
            while self.peek(0).is_some_and(|c| c != '\n') {
                self.at += 1;
            }
        }
    }

    /// POSIX `{` and `}` are reserved words, not operators: they group only
    /// where a command starts, and elsewhere -- `find -exec rm {} ;`,
    /// `xargs -I {}`, `{a,b}` -- they are ordinary word characters.
    /// PowerShell and cmd braces keep their own meaning.
    fn brace_is_text(&self, ch: char, pending: &Pending) -> bool {
        matches!(ch, '{' | '}')
            && self.dialect == Dialect::Posix
            && (pending.started
                || !pending.command.words.is_empty()
                || self
                    .peek(1)
                    .is_some_and(|next| !" \t\n\r;&|<>()".contains(next)))
    }

    fn skip_block_comment(&mut self) {
        while let Some(ch) = self.peek(0) {
            self.at += 1;
            if ch == '#' && self.peek(0) == Some('>') {
                self.at += 1;
                return;
            }
        }
    }

    /// Read the target of an output redirection that starts at `>`.
    fn redirect(&mut self, pending: &mut Pending, depth: usize) -> Result<(), TooDeep> {
        while matches!(self.peek(0), Some('>' | '|')) {
            self.at += 1;
        }
        let duplicate = self.peek(0) == Some('&');
        if duplicate {
            self.at += 1;
        }
        let target = self.redirection_target(depth)?;
        pending.command.uncertain |= !target.started || target.command.uncertain;
        let descriptor = target.started
            && !target.word.dynamic
            && (target.word.text == "-"
                || (!target.word.text.is_empty()
                    && target.word.text.bytes().all(|byte| byte.is_ascii_digit())));
        if !duplicate || !descriptor {
            pending.command.writes.push(target.word);
        }
        Ok(())
    }

    fn redirection_target(&mut self, depth: usize) -> Result<Pending, TooDeep> {
        while matches!(self.peek(0), Some(' ' | '\t')) {
            self.at += 1;
        }
        let mut target = Pending::default();
        while let Some(ch) = self.peek(0) {
            if matches!(
                ch,
                ' ' | '\t'
                    | '\r'
                    | '\n'
                    | '\u{3}'
                    | '\u{4}'
                    | ';'
                    | '|'
                    | '&'
                    | '<'
                    | '>'
                    | '('
                    | ')'
            ) {
                break;
            }
            self.word_char(&mut target, depth)?;
        }
        Ok(target)
    }

    /// Run a nested sequence for a substitution inside the current word.
    fn nested(&mut self, pending: &mut Pending, close: char, depth: usize) -> Result<(), TooDeep> {
        pending.word.dynamic = true;
        pending.started = true;
        self.sequence(Some(close), depth + 1)
    }

    /// Consume one unquoted word character, or a whole quoted span.
    fn word_char(&mut self, pending: &mut Pending, depth: usize) -> Result<(), TooDeep> {
        let Some(ch) = self.peek(0) else {
            return Ok(());
        };
        self.at += 1;
        // Only before a plain path character, which a backslash cannot change.
        let drive = matches!(pending.word.text.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
            && !pending.quoted_or_escaped
            && self.peek(0).is_none_or(|next| {
                is_name(next) || matches!(next, '-' | '.' | '/' | '@' | '~' | '+' | '%' | ',')
            });
        match (ch, self.dialect) {
            // `C:\work` is a Windows path even when read as POSIX.
            ('\\', Dialect::Posix) if drive => pending.push(ch),
            ('\\', Dialect::Posix) | ('`', Dialect::PowerShell) | ('^', Dialect::Cmd) => {
                pending.quoted_or_escaped = true;
                match self.peek(0) {
                    Some('\n') => self.at += 1,
                    // A terminal turns Enter's `\r` into a line end.
                    Some('\r') => {
                        self.at += 1;
                        if self.peek(0) == Some('\n') {
                            self.at += 1;
                        }
                    }
                    Some(next) => {
                        self.at += 1;
                        pending.push(next);
                    }
                    None => {}
                }
            }
            ('`', Dialect::Posix) => {
                pending.word.text.push('$');
                self.nested(pending, '`', depth)?;
            }
            ('$', Dialect::Posix | Dialect::PowerShell) if self.peek(0) == Some('(') => {
                self.at += 1;
                pending.push('$');
                self.nested(pending, ')', depth)?;
            }
            ('$', Dialect::Posix | Dialect::PowerShell) if self.peek(0) == Some('{') => {
                // `${NAME}` stays one word, so its path reads as a variable.
                pending.push('$');
                while let Some(next) = self.peek(0) {
                    self.at += 1;
                    pending.word.text.push(next);
                    if next == '}' {
                        break;
                    }
                }
            }
            ('$', Dialect::Posix) if self.peek(0) == Some('\'') => {
                self.ansi_quoted(pending);
            }
            ('{', Dialect::Posix) if self.peek(0) != Some('}') => {
                pending.word.dynamic = true;
                pending.command.uncertain = true;
                pending.push(ch);
            }
            ('\'', Dialect::Posix | Dialect::PowerShell) => {
                pending.started = true;
                pending.quoted_or_escaped = true;
                while let Some(next) = self.peek(0) {
                    self.at += 1;
                    if next == '\'' {
                        if self.dialect == Dialect::PowerShell && self.peek(0) == Some('\'') {
                            self.at += 1;
                        } else {
                            break;
                        }
                    }
                    pending.word.text.push(next);
                }
            }
            ('"', _) => {
                pending.started = true;
                pending.quoted_or_escaped = true;
                self.dquoted(pending, depth)?;
            }
            _ => pending.push(ch),
        }
        Ok(())
    }

    fn ansi_quoted(&mut self, pending: &mut Pending) {
        self.at += 1;
        pending.started = true;
        pending.quoted_or_escaped = true;
        let mut bytes = Vec::new();
        let mut closed = false;
        while let Some(ch) = self.peek(0) {
            self.at += 1;
            match ch {
                '\'' => {
                    closed = true;
                    break;
                }
                '\\' => {
                    // Escape semantics can depend on the shell and locale.
                    // Capture concrete bytes for restrictions only.
                    pending.command.uncertain = true;
                    self.ansi_escape(&mut bytes);
                }
                _ => bytes.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes()),
            }
        }
        pending.command.uncertain |= !closed;
        let end = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        match std::str::from_utf8(&bytes[..end]) {
            Ok(text) => pending.word.text.push_str(text),
            Err(_) => pending.word.dynamic = true,
        }
    }

    fn ansi_escape(&mut self, bytes: &mut Vec<u8>) {
        let Some(escape) = self.peek(0) else { return };
        self.at += 1;
        let byte = match escape {
            'a' => Some(7),
            'b' => Some(8),
            'e' | 'E' => Some(27),
            'f' => Some(12),
            'n' => Some(b'\n'),
            'r' => Some(b'\r'),
            't' => Some(b'\t'),
            'v' => Some(11),
            '\\' | '\'' | '"' | '?' => Some(escape as u8),
            'c' => match self.peek(0) {
                Some(control) if control.is_ascii() => {
                    self.at += 1;
                    Some(if control == '?' {
                        127
                    } else {
                        (control as u8) & 0x1f
                    })
                }
                _ => None,
            },
            'x' => self.escape_digits(16, 2).map(|value| value as u8),
            '0'..='7' => {
                self.at -= 1;
                self.escape_digits(8, 3).map(|value| value as u8)
            }
            'u' | 'U' => {
                let width = if escape == 'u' { 4 } else { 8 };
                if let Some(ch) = self.escape_digits(16, width).and_then(char::from_u32) {
                    bytes.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                    return;
                }
                None
            }
            _ => None,
        };
        if let Some(byte) = byte {
            bytes.push(byte);
        } else {
            bytes.push(b'\\');
            bytes.extend_from_slice(escape.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }

    fn escape_digits(&mut self, radix: u32, limit: usize) -> Option<u32> {
        let mut value = self.peek(0)?.to_digit(radix)?;
        self.at += 1;
        for _ in 1..limit {
            let Some(digit) = self.peek(0).and_then(|ch| ch.to_digit(radix)) else {
                break;
            };
            self.at += 1;
            value = value * radix + digit;
        }
        Some(value)
    }

    fn dquoted(&mut self, pending: &mut Pending, depth: usize) -> Result<(), TooDeep> {
        while let Some(ch) = self.peek(0) {
            self.at += 1;
            match (ch, self.dialect) {
                ('"', Dialect::PowerShell) if self.peek(0) == Some('"') => {
                    self.at += 1;
                    pending.word.text.push('"');
                }
                ('"', _) => return Ok(()),
                ('\\', Dialect::Posix) if matches!(self.peek(0), Some('"' | '\\' | '$' | '`')) => {
                    if let Some(next) = self.peek(0) {
                        self.at += 1;
                        pending.word.text.push(next);
                    }
                }
                ('`', Dialect::PowerShell) => {
                    if let Some(next) = self.peek(0) {
                        self.at += 1;
                        pending.word.text.push(next);
                    }
                }
                ('`', Dialect::Posix) => {
                    pending.word.text.push('$');
                    self.nested(pending, '`', depth)?;
                }
                ('$', Dialect::Posix | Dialect::PowerShell) if self.peek(0) == Some('(') => {
                    self.at += 1;
                    pending.word.text.push('$');
                    self.nested(pending, ')', depth)?;
                }
                _ => pending.word.text.push(ch),
            }
        }
        Ok(())
    }
}
