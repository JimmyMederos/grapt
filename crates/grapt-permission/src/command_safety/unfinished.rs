//! Which typed terminal input does not yet end a command line.
use super::dialect::ShellDialect as Dialect;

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
