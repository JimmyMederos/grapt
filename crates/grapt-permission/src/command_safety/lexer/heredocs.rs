//! Where the lexer meets a here-document: at its operator, and at the end of
//! the line that opened it.
use super::{
    words::{runs_command, EXPANDED},
    Lexer, Output, Pending, TooDeep,
};
use crate::command_safety::heredoc::{Heredoc, Opener, Shift};

impl Lexer {
    /// Read the word after `<<` and leave its body for the end of the line.
    pub(super) fn open_heredoc(
        &mut self,
        pending: &mut Pending,
        depth: usize,
    ) -> Result<(), TooDeep> {
        if self.shift == Shift::Operator {
            return Ok(());
        }
        let strip_tabs = self.peek(0) == Some('-');
        self.at += usize::from(strip_tabs);
        let from = self.at;
        let target = self.redirection_target(depth)?;
        let id = self.heredocs.len();
        let known = self.shift == Shift::Heredoc
            && self.backticks == 0
            // Each body looked for in vain is a read of all the rest.
            && !self.unended
            && !target.command.uncertain
            && !target.word.unread()
            && self.peek(0) != Some('\r')
            && !pending.shape.subscript
            // A pattern can hold `<<`.
            && !pending.testing;
        let opener = Opener::new(
            id,
            strip_tabs,
            &self.chars[from..self.at],
            &target.word.text,
            target.quoted_or_escaped,
        );
        let Some(opener) = opener.filter(|_| known) else {
            self.unread = true;
            return Ok(());
        };
        let heredoc = Heredoc {
            id,
            ..Heredoc::default()
        };
        self.heredocs.push(heredoc.clone());
        pending.command.heredocs.push(heredoc);
        self.openers.push(opener);
        Ok(())
    }

    /// Read the bodies the finished line opened, in the order it did.
    pub(super) fn read_heredocs(&mut self, depth: usize) -> Result<(), TooDeep> {
        for opener in std::mem::take(&mut self.openers) {
            let Some((body, next)) = opener.body(&self.chars, self.at, self.substitutions > 0)
            else {
                self.unread = true;
                self.unended = true;
                return Ok(());
            };
            let key = body.iter().find(|ch| matches!(ch, '\u{3}' | '\u{4}'));
            let key = key.copied();
            let mut read = Heredoc {
                id: opener.id,
                ..Heredoc::default()
            };
            if opener.quoted {
                read.body = body.iter().collect();
            } else {
                let body = body.to_vec();
                self.expand_heredoc(body, &mut read, depth)?;
            }
            self.heredocs[opener.id] = read;
            self.at = next;
            if let Some(key) = key {
                self.refuse_typed(key);
            }
        }
        Ok(())
    }

    /// Read an unquoted body as the shell expands it: quotes are plain text
    /// there and hide no substitution.
    fn expand_heredoc(
        &mut self,
        body: Vec<char>,
        read: &mut Heredoc,
        depth: usize,
    ) -> Result<(), TooDeep> {
        let text = std::mem::replace(&mut self.chars, body);
        let resume = std::mem::take(&mut self.at);
        let from = self.out.len();
        while let Some(ch) = self.peek(0) {
            if ch == '$' {
                self.refuse_split_operator(1, EXPANDED);
            }
            self.at += 1;
            match (ch, self.peek(0)) {
                ('\\', Some('\n')) => {
                    self.at += 1;
                }
                ('\\', Some('\r')) => {
                    self.unread |= self.peek(1) == Some('\n');
                    read.body.push(ch);
                }
                ('\\', Some(escaped @ ('\\' | '$' | '`'))) => {
                    self.at += 1;
                    read.body.push(escaped);
                }
                ('`', _) => {
                    read.dynamic = true;
                    self.backtick(&mut Pending::default(), depth)?;
                    self.unread |= self.unclosed;
                }
                ('$', Some('(')) => {
                    self.at += 1;
                    read.dynamic = true;
                    self.nested(&mut Pending::default(), Some(')'), depth)?;
                    self.unread |= self.unclosed;
                }
                (_, next) => {
                    self.unread |= ch == '$' && next == Some('{') && runs_command(self.joined(1));
                    read.body.push(ch);
                }
            }
        }
        // What the body's own commands write reaches whoever reads the body.
        self.resolve_words(from, Output::Unknown);
        self.chars = text;
        self.at = resume;
        Ok(())
    }
}
