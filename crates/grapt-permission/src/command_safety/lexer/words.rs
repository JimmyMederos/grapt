//! The characters of one word: quotes, escapes and expansions.
use super::{is_name, Dialect, Keys, Lexer, Pending, TooDeep, MAX_NESTING};

/// What can follow a `$`, `<`, `>` or `(` to make another operator of it.
pub(super) const EXPANDED: &str = "(){}[]<>&|'\"";

/// Whether what follows `${` makes it a command substitution.
pub(super) fn runs_command(next: Option<char>) -> bool {
    matches!(next, Some(' ' | '\t' | '\n' | '\r' | '|'))
}

impl Lexer {
    /// The character at `ahead` once line continuations before it are gone.
    pub(super) fn joined(&self, mut ahead: usize) -> Option<char> {
        while self.peek(ahead) == Some('\\') && self.peek(ahead + 1) == Some('\n') {
            ahead += 2;
        }
        self.peek(ahead)
    }

    /// POSIX shells join continued lines before they read operators, so a
    /// `\` and a line end can stand inside `$(`, `<<` or `((`. Such an operator,
    /// continued at `ahead` by one of `next`, is not read further.
    pub(super) fn refuse_split_operator(&mut self, ahead: usize, next: &str) {
        self.unread |= self.dialect == Dialect::Posix
            && self.peek(ahead) == Some('\\')
            && self.peek(ahead + 1) == Some('\n')
            && self
                .joined(ahead)
                .is_some_and(|joined| next.contains(joined));
    }

    /// Read a backtick substitution as its shell does: up to the next backtick
    /// without a backslash, whatever quotes or comments stand between, and
    /// with one level of backslashes removed.
    pub(super) fn backtick(&mut self, pending: &mut Pending, depth: usize) -> Result<(), TooDeep> {
        pending.word.text.push('$');
        let mut body = Vec::new();
        let (mut closed, mut disputed) = (false, false);
        while let Some(ch) = self.peek(0) {
            self.at += 1;
            match (ch, self.peek(0)) {
                ('`', _) => {
                    closed = true;
                    break;
                }
                ('\\', Some(escaped @ ('`' | '\\' | '$'))) => {
                    self.at += 1;
                    body.push(escaped);
                }
                (_, next) => {
                    // Only inside double quotes is this one removed as well.
                    disputed |= ch == '\\' && next == Some('"');
                    body.push(ch);
                }
            }
        }
        self.unread |= closed && disputed;
        let text = std::mem::replace(&mut self.chars, body);
        let resume = std::mem::take(&mut self.at);
        self.backticks += 1;
        self.nested(pending, None, depth)?;
        self.backticks -= 1;
        self.chars = text;
        self.at = resume;
        self.unclosed = !closed;
        Ok(())
    }

    /// Read the rest of a POSIX `${...}`, whose words can run commands. In
    /// double quotes (`quoted`) its operator decides what a single quote is.
    fn braced(&mut self, pending: &mut Pending, quoted: bool, depth: usize) -> Result<(), TooDeep> {
        if depth > MAX_NESTING {
            return Err(TooDeep);
        }
        // bash 5.3 and ksh run `${ cmd; }` and `${| cmd; }`.
        self.unread |= runs_command(self.joined(0));
        while let Some(ch) = self.peek(0) {
            self.unread |=
                quoted && (ch == '\'' || (ch == '$' && matches!(self.peek(1), Some('\'' | '"'))));
            match ch {
                '$' if self.peek(1) == Some('{') => {
                    self.at += 2;
                    pending.word.text.push_str("${");
                    self.braced(pending, quoted, depth + 1)?;
                }
                '$' | '`' | '\\' | '\'' | '"' => self.word_char(pending, depth)?,
                _ => {
                    self.at += 1;
                    self.refuse_typed(ch);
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
    pub(super) fn word_char(&mut self, pending: &mut Pending, depth: usize) -> Result<(), TooDeep> {
        let Some(ch) = self.peek(0) else {
            return Ok(());
        };
        if ch == '$' {
            self.refuse_split_operator(1, EXPANDED);
        }
        self.at += 1;
        // Only before a plain path character, which a backslash cannot change.
        let drive = matches!(pending.word.text.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
            && !pending.quoted_or_escaped
            && self.peek(0).is_none_or(|next| {
                is_name(next) || matches!(next, '-' | '.' | '/' | '@' | '~' | '+' | '%' | ',')
            });
        match (ch, self.dialect) {
            // A word after a drive letter is a Windows path even when read as POSIX.
            ('\\', Dialect::Posix) if drive => pending.push(ch),
            ('\\', Dialect::Posix) | ('`', Dialect::PowerShell) | ('^', Dialect::Cmd) => {
                // A joined line quotes nothing: `fi` stays a reserved word.
                pending.quoted_or_escaped |= self.peek(0) != Some('\n');
                match self.peek(0) {
                    Some('\n') => self.at += 1,
                    Some('\r') if self.dialect == Dialect::Posix => {
                        self.at += 1;
                        // Some shells join the lines of a `\r\n` as well.
                        self.unread |= self.keys == Keys::Refused || self.peek(0) == Some('\n');
                        pending.push('\r');
                    }
                    Some('\r') => self.at += 1 + usize::from(self.peek(1) == Some('\n')),
                    Some(next) => {
                        self.at += 1;
                        self.refuse_typed(next);
                        pending.push(next);
                    }
                    None => {}
                }
            }
            ('`', Dialect::Posix) => {
                self.backtick(pending, depth)?;
            }
            ('$', Dialect::Posix | Dialect::PowerShell) if self.peek(0) == Some('(') => {
                self.at += 1;
                pending.push('$');
                self.nested(pending, Some(')'), depth)?;
            }
            ('$', Dialect::Posix | Dialect::PowerShell) if self.peek(0) == Some('{') => {
                // `${NAME}` stays one word, so its path reads as a variable.
                pending.push('$');
                if self.dialect == Dialect::Posix {
                    self.at += 1;
                    pending.word.text.push('{');
                    return self.braced(pending, false, depth + 1);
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
            ('$', Dialect::Posix) if self.peek(0) == Some('"') => {
                self.at += 1;
                pending.started = true;
                pending.quoted_or_escaped = true;
                // bash drops the `$` and may translate the text; dash keeps it.
                pending.command.uncertain = true;
                self.dquoted(pending, depth + 1)?;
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
                    self.refuse_typed(next);
                    pending.word.text.push(next);
                }
            }
            ('"', _) => {
                pending.started = true;
                pending.quoted_or_escaped = true;
                self.dquoted(pending, depth + 1)?;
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
            self.refuse_typed(ch);
            match ch {
                '\'' => {
                    closed = true;
                    break;
                }
                '\\' => {
                    // Escape semantics can depend on the shell and locale.
                    // Capture concrete bytes for restrictions only.
                    pending.command.uncertain = true;
                    // dash has no `$'...'`: its quote ends here. After `\c`
                    // bash still ends or escapes at the next character.
                    self.unread |= match self.peek(0) {
                        Some('\'') => true,
                        Some('c') => matches!(self.peek(1), Some('\'' | '\\')),
                        _ => false,
                    };
                    self.ansi_escape(&mut bytes);
                }
                _ => bytes.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes()),
            }
        }
        pending.command.uncertain |= !closed;
        self.unread |= !closed;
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
        self.refuse_typed(escape);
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
                    self.refuse_typed(control);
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
        if depth > MAX_NESTING {
            return Err(TooDeep);
        }
        while let Some(ch) = self.peek(0) {
            if ch == '$' {
                self.refuse_split_operator(1, EXPANDED);
            }
            self.at += 1;
            self.refuse_typed(ch);
            match (ch, self.dialect) {
                ('"', Dialect::PowerShell) if self.peek(0) == Some('"') => {
                    self.at += 1;
                    pending.word.text.push('"');
                }
                ('"', _) => return Ok(()),
                ('\\', Dialect::Posix) if self.peek(0) == Some('\n') => self.at += 1,
                ('\\', Dialect::Posix) if self.peek(0) == Some('\r') => {
                    self.unread |= self.peek(1) == Some('\n');
                    pending.word.text.push(ch);
                }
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
                    self.backtick(pending, depth)?;
                }
                ('$', Dialect::Posix | Dialect::PowerShell) if self.peek(0) == Some('(') => {
                    self.at += 1;
                    pending.word.text.push('$');
                    self.nested(pending, Some(')'), depth)?;
                }
                ('$', Dialect::Posix) if self.peek(0) == Some('{') => {
                    self.at += 1;
                    pending.word.text.push_str("${");
                    self.braced(pending, true, depth + 1)?;
                }
                _ => pending.word.text.push(ch),
            }
        }
        Ok(())
    }
}
