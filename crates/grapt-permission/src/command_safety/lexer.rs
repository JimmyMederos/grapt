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
mod stages;
mod words;

use stages::{forget_outputs, Compound, Leading, Pattern, Shape};
use words::EXPANDED;

/// One word after quote removal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Word {
    pub text: String,
    /// Part of the word is produced at run time (`$(...)`, `<(...)`, backticks).
    pub dynamic: bool,
    /// The position after it in the text it was read from, or 0 for a word
    /// that stands in none.
    pub end: usize,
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
    /// Its group, loop or process substitution reads another command's output
    /// or a file, and it takes no input of its own.
    pub inherits: bool,
    /// Its own redirection replaces the input of the group it stands in.
    own_input: bool,
    pub output: Output,
    pub uncertain: bool,
    /// Opened by a `(` straight after the previous command's words.
    pub argument_group: bool,
    pub heredocs: Vec<Heredoc>,
    /// Names the pipe it reads, or 0.
    pub pipe: usize,
    /// No command: the text holds a form a shell could read otherwise.
    pub unread: bool,
    /// No command: a brace in the text matches no other, or groups in bash
    /// only. PowerShell's braces read that way too.
    pub uneven: bool,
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

/// Where a command's output goes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Output {
    /// Nowhere it could be run from.
    #[default]
    Shown,
    /// Into the command at this place when it reads the pipe of this name;
    /// otherwise into a group or loop.
    Piped(usize, usize),
    /// Into a word of the command being read.
    Word,
    /// Into a word, or the redirected input, of the command at this place.
    Argument(usize),
    /// Into something this lexer does not follow.
    Unknown,
}

/// Lexing gave up: the text nests deeper than any reading is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TooDeep;

const MAX_NESTING: usize = 32;

/// What `\r`, Ctrl-C and Ctrl-D (U+0003, U+0004) are in a POSIX text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Keys {
    /// Keys: they end a line typed into a terminal, which has already turned
    /// every `\r` into a line end.
    Typed,
    /// Characters of a word, so a text where that matters is refused.
    Refused,
    /// Characters of a word, read as such.
    Text,
    /// The same in a script given to a shell, but for a `\r` before a line end.
    Script,
}

/// `fed` when the shell reading `text` is given input nobody has seen.
pub(super) fn lex(
    text: &str,
    dialect: Dialect,
    fed: bool,
    keys: Keys,
) -> Result<Vec<Command>, TooDeep> {
    let mut lexer = Lexer {
        chars: text.chars().collect(),
        at: 0,
        dialect,
        keys: if dialect == Dialect::Posix {
            keys
        } else {
            Keys::Typed
        },
        out: Vec::new(),
        argument_group: false,
        testing: false,
        openers: Vec::new(),
        heredocs: Vec::new(),
        shift: Shift::Heredoc,
        backticks: 0,
        substitutions: 0,
        unclosed: false,
        unended: false,
        fed,
        fills_process: false,
        pipes: 0,
        uneven: false,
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
    // A process substitution's input can also be reached through a descriptor.
    if lexer.fills_process {
        forget_outputs(&mut lexer.out);
    }
    if lexer.unread || lexer.uneven {
        lexer.out.push(Command {
            unread: lexer.unread,
            uneven: lexer.uneven,
            ..Command::default()
        });
    }
    Ok(lexer.out)
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
    dialect: Dialect,
    keys: Keys,
    out: Vec<Command>,
    argument_group: bool,
    /// The next sequence is a parenthesis inside a `[[ ... ]]`.
    testing: bool,
    /// Here-documents whose bodies start after the current line.
    openers: Vec<Opener>,
    heredocs: Vec<Heredoc>,
    shift: Shift,
    /// How many backtick substitutions are open.
    backticks: usize,
    /// How many `$(...)`, `<(...)` and `>(...)` are open.
    substitutions: usize,
    /// The last nested sequence ended with the text, not at its close.
    unclosed: bool,
    /// A here-document had no end every shell agrees on.
    unended: bool,
    /// The commands of the current sequence inherit input nobody has seen.
    fed: bool,
    /// The text holds a `>(...)`.
    fills_process: bool,
    /// How many pipes were read.
    pipes: usize,
    /// The braces of the POSIX groups do not match in every shell.
    uneven: bool,
    unread: bool,
}

/// The command being assembled at one nesting level.
#[derive(Default)]
struct Pending {
    command: Command,
    word: Word,
    started: bool,
    quoted_or_escaped: bool,
    /// The position after the word so far.
    end: usize,
    shape: Shape,
    /// Inside a `[[ ... ]]`. To bash its operators split no commands and its
    /// words are not reserved; dash reads commands there.
    testing: bool,
    /// This is a parenthesis of that test. As a pattern it can hold any
    /// character, so `|` and `;` are no errors in it.
    test_group: bool,
    /// What the next characters of that test could still belong to.
    pattern: Pattern,
    /// Where the group or loop just closed started: what follows it, such as
    /// a pipe or a redirection, applies to all of it.
    stage: Option<usize>,
    compound: Option<Compound>,
    /// The next group is a function's body.
    function: bool,
    /// A `case` stands where a command starts.
    case: bool,
    /// The first command read since the last one was finished.
    start: usize,
}

impl Pending {
    fn end_word(&mut self) {
        if self.started {
            self.shape.disputed |= self.shape.detached;
            self.shape.subscript |= opens_subscript(&self.word.text);
            self.note_reserved();
            self.word.end = self.end;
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

    /// Lex commands until `close` (or the end), appending them to `out`.
    fn sequence(&mut self, close: Option<char>, depth: usize) -> Result<(), TooDeep> {
        if depth > MAX_NESTING {
            return Err(TooDeep);
        }
        let testing = std::mem::take(&mut self.testing);
        let mut pending = Pending {
            start: self.out.len(),
            testing,
            test_group: testing,
            ..Pending::default()
        };
        pending.command.argument_group = std::mem::take(&mut self.argument_group);
        self.unclosed = close.is_some();
        while let Some(ch) = self.peek(0) {
            if Some(ch) == close && !self.brace_is_text(ch, &pending) {
                self.at += 1;
                self.unclosed = false;
                break;
            }
            self.sequence_char(ch, &mut pending, depth)?;
            if pending.started {
                pending.end = self.at;
            }
            // The `)` or `}` of a pattern would end this too early.
            self.unread |= pending.case && close.is_some() && self.dialect == Dialect::Posix;
            self.unclosed = close.is_some();
        }
        self.finish(&mut pending, false);
        let cut = if pending.test_group {
            self.unclosed
        } else {
            pending.testing
        };
        self.unread |= cut && self.dialect == Dialect::Posix;
        Ok(())
    }

    fn sequence_char(
        &mut self,
        ch: char,
        pending: &mut Pending,
        depth: usize,
    ) -> Result<(), TooDeep> {
        match ch {
            '<' | '>' | '(' => self.refuse_split_operator(1, EXPANDED),
            '|' => self.refuse_split_operator(1, "|&"),
            '&' => self.refuse_split_operator(1, "&>"),
            _ => {}
        }
        match ch {
            ',' | '=' | ';' if self.dialect == Dialect::Cmd => {
                self.at += 1;
                pending.end_word();
                // Only here is `==` an operator; elsewhere it separates words.
                if ch == '=' && self.peek(0) == Some('=') && pending.command.compares() {
                    self.at += 1;
                    pending.command.words.push(Word {
                        text: "==".to_owned(),
                        ..Word::default()
                    });
                }
            }
            ' ' | '\t' => {
                self.at += 1;
                pending.end_pattern();
            }
            '\r' | '\u{3}' | '\u{4}' if self.is_text(ch) => self.word_char(pending, depth)?,
            '\n' | '\r' | '\u{3}' | '\u{4}' | ';' => self.end_line(ch, pending, depth)?,
            '|' => self.lex_pipe(pending),
            '&' if self.peek(1) == Some('>') && self.dialect == Dialect::Posix => {
                self.at += 1;
                pending.end_word();
                self.redirect(pending, depth)?;
                pending.shape.detached =
                    !pending.command.words.is_empty() || pending.stage.is_some();
            }
            '&' => {
                self.at += 1;
                pending.end_word();
                pending.pattern = Pattern::Ended;
                if self.peek(0) == Some('&') {
                    self.at += 1;
                } else {
                    self.refuse_in_test(pending);
                }
                self.finish(pending, false);
            }
            '>' if self.peek(1) == Some('(') && self.dialect == Dialect::Posix => {
                self.at += 2;
                self.fills_process = true;
                let fed = std::mem::replace(&mut self.fed, true);
                self.nested(pending, Some(')'), depth)?;
                self.fed = fed;
            }
            '>' => self.lex_output_redirect(pending, depth)?,
            '<' if self.peek(1) == Some('(') && self.dialect == Dialect::Posix => {
                self.at += 2;
                self.nested(pending, Some(')'), depth)?;
            }
            '<' if self.dialect != Dialect::PowerShell => self.input_redirect(pending, depth)?,
            '<' => {
                self.at += 1;
                pending.end_word();
            }
            '{' | '}' if self.brace_is_text(ch, pending) => self.word_char(pending, depth)?,
            '(' | '{' => {
                self.at += 1;
                let glued = pending.started;
                pending.end_word();
                let pattern = pending.pattern_after_group(glued);
                self.group(ch, pending, depth)?;
                pending.pattern = pattern;
            }
            ')' | '}' => {
                self.at += 1;
                self.uneven |= ch == '}' && self.dialect == Dialect::Posix;
                self.finish(pending, false);
            }
            '#' if !pending.started && self.dialect != Dialect::Cmd => {
                // Arithmetic and patterns have no comments, so bash reads past
                // this one.
                self.unread |= self.dialect == Dialect::Posix
                    && (self.shift != Shift::Heredoc || pending.shape.subscript || pending.testing);
                self.skip_comment();
            }
            _ => self.word_char(pending, depth)?,
        }
        Ok(())
    }

    /// Whether the key `ch` here is read as part of its word.
    fn is_text(&self, ch: char) -> bool {
        match self.keys {
            Keys::Typed | Keys::Refused => false,
            Keys::Text => true,
            Keys::Script => ch != '\r' || self.peek(1) != Some('\n'),
        }
    }

    /// Ctrl-C and Ctrl-D typed inside a quote, body or group end all of it, not
    /// only a line.
    fn refuse_typed(&mut self, ch: char) {
        self.unread |= matches!(ch, '\u{3}' | '\u{4}')
            && self.keys == Keys::Typed
            && self.dialect == Dialect::Posix;
    }

    fn end_line(&mut self, ch: char, pending: &mut Pending, depth: usize) -> Result<(), TooDeep> {
        self.at += 1;
        pending.end_pattern();
        let key = !matches!(ch, '\n' | ';');
        // Only on an empty line does Ctrl-D end anything: elsewhere the shell
        // reads on, as if it was not there.
        let holds = !pending.command.words.is_empty() || pending.stage.is_some();
        let goes_on = !matches!(self.peek(0), None | Some('\n' | '\r' | '\u{3}' | '\u{4}'));
        if depth > 0 || (ch == '\u{4}' && (holds || goes_on)) {
            self.refuse_typed(ch);
        }
        if key && self.keys != Keys::Typed {
            // Before a line end, a `\r` is only part of the last word.
            self.unread |= ch != '\r' || self.peek(0) != Some('\n') || pending.ends_reserved();
        } else if ch != '\n' {
            self.refuse_in_test(pending);
        }
        if ch == ';' || !pending.awaits_stage() {
            self.finish(pending, false);
        }
        if ch == '\n' {
            self.read_heredocs(depth)?;
        } else if key {
            // Only a terminal ends the line here.
            self.unread |= !self.openers.is_empty()
                || (self.keys != Keys::Typed && pending.compound.is_some());
        }
        Ok(())
    }

    fn lex_pipe(&mut self, pending: &mut Pending) {
        self.at += 1;
        pending.end_word();
        let regex = matches!(pending.pattern, Pattern::Awaited | Pattern::Regex);
        let piped = match self.peek(0) {
            Some('|') => {
                self.at += 1;
                false
            }
            Some('&') => {
                self.at += 1;
                self.refuse_in_test(pending);
                true
            }
            _ => {
                if !regex {
                    self.refuse_in_test(pending);
                }
                true
            }
        };
        self.finish(pending, piped);
        pending.pattern = if regex {
            Pattern::Regex
        } else {
            Pattern::Ended
        };
    }

    fn lex_output_redirect(&mut self, pending: &mut Pending, depth: usize) -> Result<(), TooDeep> {
        self.end_before_redirect(pending);
        self.redirect(pending, depth)
    }

    /// End the word before a redirection; whether it redirects the input a
    /// command reads by default.
    fn end_before_redirect(&self, pending: &mut Pending) -> bool {
        // Only unquoted stream numbers are adjacent descriptor prefixes.
        if pending.started
            && !pending.quoted_or_escaped
            && pending
                .word
                .text
                .chars()
                .all(|c| c.is_ascii_digit() || (c == '*' && self.dialect == Dialect::PowerShell))
        {
            let descriptor = std::mem::take(&mut pending.word);
            pending.started = false;
            return matches!(descriptor.text.as_str(), "" | "0");
        }
        pending.end_word();
        true
    }

    fn input_redirect(&mut self, pending: &mut Pending, depth: usize) -> Result<(), TooDeep> {
        pending.command.own_input |= self.end_before_redirect(pending);
        pending.shape.redirected = true;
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
            let typed = self.keys == Keys::Typed;
            let posix = self.dialect == Dialect::Posix;
            let ends = |c| match c {
                '\r' => typed,
                '\u{3}' | '\u{4}' => typed && posix,
                _ => c == '\n',
            };
            while self.peek(0).is_some_and(|c| !ends(c)) {
                self.at += 1;
            }
        }
    }

    /// POSIX `{` and `}` are reserved words, not operators: they group only
    /// where a command starts or after another reserved word, and elsewhere -- `find -exec rm {} ;`,
    /// `xargs -I {}`, `{a,b}` -- they are ordinary word characters.
    /// PowerShell and cmd braces keep their own meaning.
    fn brace_is_text(&self, ch: char, pending: &Pending) -> bool {
        matches!(ch, '{' | '}')
            && self.dialect == Dialect::Posix
            && (pending.started
                || pending.shape.redirected
                || !(pending.command.words.is_empty()
                    || (ch == '{' && pending.shape.leading != Leading::Argument)
                    || (ch == '}' && pending.closed()))
                || self
                    .joined(1)
                    .is_some_and(|next| !" \t\n;&|<>()".contains(next)))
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
        pending.shape.redirected = true;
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
            let ends = match ch {
                '\r' | '\u{3}' | '\u{4}' => !self.is_text(ch),
                _ => " \t\n;|&<>()".contains(ch),
            };
            if ends {
                break;
            }
            self.word_char(&mut target, depth)?;
        }
        Ok(target)
    }

    /// Run a nested sequence for a substitution inside the current word.
    fn nested(
        &mut self,
        pending: &mut Pending,
        close: Option<char>,
        depth: usize,
    ) -> Result<(), TooDeep> {
        pending.word.dynamic = true;
        pending.started = true;
        let shift = if close.is_some() && self.peek(0) == Some('(') {
            Shift::in_arithmetic(&self.chars[self.at + 1..])
        } else if close.is_some() && self.joined(0) == Some('(') {
            Shift::Unknown
        } else {
            Shift::Heredoc
        };
        let shift = std::mem::replace(&mut self.shift, shift);
        let openers = std::mem::take(&mut self.openers);
        let from = self.at;
        let first = self.out.len();
        // A substitution reads the input of the command it stands in.
        let fed = self.fed;
        self.fed = pending.command.piped || self.inherits(pending);
        self.substitutions += usize::from(close.is_some());
        self.sequence(close, depth + 1)?;
        self.substitutions -= usize::from(close.is_some());
        self.fed = fed;
        self.shift = shift;
        self.send(first, Output::Word);
        // Shells disagree on where a body starts when its line ends inside
        // or outside a substitution.
        self.unread |= !self.openers.is_empty()
            || (!openers.is_empty() && self.chars[from..self.at].contains(&'\n'));
        self.openers = openers;
        Ok(())
    }
}
