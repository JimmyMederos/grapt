//! A conservative word splitter for POSIX shells, PowerShell and cmd.
//!
//! It is not a shell parser: it finds the simple commands a text could run,
//! with their words after quote removal, the files their redirections write,
//! and whether their input is piped. Command substitutions, subshells and
//! script blocks become commands of their own, so nesting cannot hide one.
//! Each dialect quotes and escapes differently; the caller lexes every text
//! once per dialect and treats any reading as a command that may run.

use super::{
    dialect::ShellDialect as Dialect,
    heredoc::{opens_subscript, Heredoc, Opener, Shift},
};

mod heredocs;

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
    pub heredocs: Vec<Heredoc>,
    /// No command: the text holds a form a shell could read otherwise.
    pub unread: bool,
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
        openers: Vec::new(),
        heredocs: Vec::new(),
        shift: Shift::Heredoc,
        backticks: 0,
        unclosed: false,
        unread: false,
    };
    lexer.sequence(None, 0)?;
    lexer.unread |= !lexer.openers.is_empty();
    for heredoc in lexer
        .out
        .iter_mut()
        .flat_map(|command| &mut command.heredocs)
    {
        if let Some(read) = lexer.heredocs.get_mut(heredoc.id) {
            *heredoc = std::mem::take(read);
        }
    }
    if lexer.unread {
        lexer.out.push(Command {
            unread: true,
            ..Command::default()
        });
    }
    Ok(lexer.out)
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
    dialect: Dialect,
    out: Vec<Command>,
    argument_group: bool,
    /// Here-documents whose bodies start after the current line.
    openers: Vec<Opener>,
    heredocs: Vec<Heredoc>,
    shift: Shift,
    /// How many backtick substitutions are open.
    backticks: usize,
    /// The last nested sequence ended with the text, not at its close.
    unclosed: bool,
    unread: bool,
}

/// The command being assembled at one nesting level.
#[derive(Default)]
struct Pending {
    command: Command,
    word: Word,
    started: bool,
    quoted_or_escaped: bool,
    /// A word so far left a `[` open.
    subscript: bool,
}

impl Pending {
    fn end_word(&mut self) {
        if self.started {
            self.subscript |= opens_subscript(&self.word.text);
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
        pending.subscript = false;
        if !command.words.is_empty()
            || !command.writes.is_empty()
            || !command.heredocs.is_empty()
            || command.uncertain
        {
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
        self.unclosed = close.is_some();
        while let Some(ch) = self.peek(0) {
            if Some(ch) == close && !self.brace_is_text(ch, &pending) {
                self.at += 1;
                self.unclosed = false;
                break;
            }
            self.sequence_char(ch, &mut pending, depth)?;
            self.unclosed = close.is_some();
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
                if ch == '\n' {
                    self.read_heredocs(depth)?;
                } else if ch != ';' && !self.openers.is_empty() {
                    // Only a terminal ends the line here.
                    self.unread = true;
                }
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
                let shift = self.shift;
                // bash reads `((` as arithmetic, dash as two subshells.
                if shift == Shift::Heredoc && ch == '(' && self.peek(0) == Some('(') {
                    self.shift = Shift::Unknown;
                }
                self.sequence(Some(if ch == '(' { ')' } else { '}' }), depth + 1)?;
                self.shift = shift;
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
        if self.dialect == Dialect::Posix && self.peek(0) == Some('<') && self.peek(1) != Some('<')
        {
            self.at += 1;
            return self.open_heredoc(pending, depth);
        }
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
        let shift = if close == ')' && self.peek(0) == Some('(') {
            Shift::in_arithmetic(&self.chars[self.at + 1..])
        } else {
            Shift::Heredoc
        };
        let shift = std::mem::replace(&mut self.shift, shift);
        let openers = std::mem::take(&mut self.openers);
        self.backticks += usize::from(close == '`');
        let from = self.at;
        self.sequence(Some(close), depth + 1)?;
        self.backticks -= usize::from(close == '`');
        self.shift = shift;
        // Shells disagree on where a body starts when its line ends inside
        // or outside a substitution.
        self.unread |= !self.openers.is_empty()
            || (!openers.is_empty() && self.chars[from..self.at].contains(&'\n'));
        self.openers = openers;
        Ok(())
    }

    /// Read the rest of a POSIX `${...}`, whose words can run commands. In
    /// double quotes (`quoted`) its operator decides what a single quote is.
    fn braced(&mut self, pending: &mut Pending, quoted: bool, depth: usize) -> Result<(), TooDeep> {
        if depth > MAX_NESTING {
            return Err(TooDeep);
        }
        while let Some(ch) = self.peek(0) {
            self.unread |= quoted && ch == '\'';
            match ch {
                '$' if self.peek(1) == Some('{') => {
                    self.at += 2;
                    pending.word.text.push_str("${");
                    self.braced(pending, quoted, depth + 1)?;
                }
                '$' | '`' | '\\' | '\'' | '"' => self.word_char(pending, depth)?,
                _ => {
                    self.at += 1;
                    pending.word.text.push(ch);
                    if ch == '}' {
                        break;
                    }
                }
            }
        }
        Ok(())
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
                if self.dialect == Dialect::Posix {
                    self.at += 1;
                    pending.word.text.push('{');
                    return self.braced(pending, false, depth);
                }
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
                ('$', Dialect::Posix) if self.peek(0) == Some('{') => {
                    self.at += 1;
                    pending.word.text.push_str("${");
                    self.braced(pending, true, depth)?;
                }
                _ => pending.word.text.push(ch),
            }
        }
        Ok(())
    }
}
