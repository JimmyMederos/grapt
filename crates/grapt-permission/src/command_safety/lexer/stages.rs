//! Which commands a pipe or redirection reaches: groups, loops and function
//! bodies hand their input and output to every command inside them.
use super::{Command, Dialect, Lexer, Output, Pending, Shift, TooDeep, Word};

/// Whether a reserved word can still start a loop or condition here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Leading {
    /// Every word so far is reserved.
    #[default]
    Reserved,
    /// After `coproc` or `function`, whose name comes first.
    Named,
    Argument,
}

/// The loops and conditions open at one nesting level, taken as one.
#[derive(Debug)]
pub(super) struct Compound {
    depth: usize,
    /// Every command in it may read input nobody has seen.
    fed: bool,
    /// It is the body of a function or coprocess: nor is it known who reads
    /// what it writes.
    called: bool,
    /// The first command whose input a redirection at its end could still set.
    input_from: usize,
    /// The same for a pipe at its end.
    output_from: usize,
}

/// A quoted `esac` ends no `case`, and a pattern can spell `fi`, so once one
/// is seen no closing word is trusted.
const NEVER_CLOSES: usize = usize::MAX / 2;

impl Command {
    /// Whether it declares a function, or starts a coprocess.
    fn declares(&self) -> (bool, bool) {
        let first = declared(&self.words).first();
        let first = first.map_or("", |word| word.text.as_str());
        (first == "function", first == "coproc")
    }
}

/// `words` from where a function or coprocess could be declared: after the
/// reserved words that only introduce a command.
fn declared(words: &[Word]) -> &[Word] {
    let introduces = |word: &&Word| {
        let text = word.text.as_str();
        is_introduction(text) || is_condition(text) || matches!(text, "time" | "-p" | "--")
    };
    &words[words.iter().take_while(introduces).count()..]
}

fn is_introduction(word: &str) -> bool {
    matches!(word, "then" | "do" | "else" | "elif" | "!")
}

fn is_condition(word: &str) -> bool {
    matches!(word, "if" | "while" | "until")
}

impl Pending {
    /// Track the reserved words of a command as `word` ends.
    pub(super) fn note_reserved(&mut self) {
        let text = self.word.text.as_str();
        let count = self.command.words.len();
        if count == 0 {
            self.leading = Leading::Reserved;
        }
        // Quoting any part of it makes a reserved word an ordinary one.
        let plain = !self.quoted_or_escaped;
        let closing = plain && matches!(text, "fi" | "done" | "esac");
        let resumes = plain && matches!(text, "then" | "do" | "else" | "elif");
        // Such a word is still reserved after these, and starts a command
        // that would be read as their arguments.
        self.disputed |= (self.closed() && resumes) || (self.tested && closing);
        self.closes += usize::from(closing && self.closes == count);
        self.tested = plain && self.test && text == "]]";
        let timed = std::mem::take(&mut self.timed);
        if self.leading == Leading::Argument {
            return;
        }
        match text {
            _ if !plain && self.leading == Leading::Named => {}
            _ if !plain => self.leading = Leading::Argument,
            _ if is_condition(text) => self.opens += 1,
            "for" | "select" => {
                self.opens += 1;
                self.leading = Leading::Argument;
            }
            "case" => {
                self.case = true;
                self.opens += NEVER_CLOSES;
                self.leading = Leading::Argument;
            }
            "[[" => {
                self.test = true;
                self.leading = Leading::Argument;
            }
            "coproc" | "function" => {
                self.bash_only = true;
                self.leading = Leading::Named;
            }
            "time" => {
                self.bash_only = true;
                self.timed = true;
            }
            "-p" if timed => self.timed = true,
            "--" if timed => {}
            _ if is_introduction(text) || self.leading == Leading::Named => {}
            _ => self.leading = Leading::Argument,
        }
    }

    /// The words so far end a loop, condition or test, so a `}` can follow.
    pub(super) fn closed(&self) -> bool {
        self.tested || (self.closes > 0 && self.closes == self.command.words.len())
    }

    /// Nothing follows a `|` yet, so its next stage may stand on a later line.
    pub(super) fn awaits_stage(&self) -> bool {
        let command = &self.command;
        command.piped
            && !self.started
            && !command.redirected_input
            && command.words.is_empty()
            && command.writes.is_empty()
            && command.heredocs.is_empty()
    }
}

impl Lexer {
    /// Whether `pending` reads input that was given to what it stands in.
    pub(super) fn inherits(&self, pending: &Pending) -> bool {
        self.fed || pending.compound.as_ref().is_some_and(|open| open.fed)
    }

    pub(super) fn finish(&mut self, pending: &mut Pending, piped_next: bool) {
        pending.end_word();
        let mut command = std::mem::take(&mut pending.command);
        pending.subscript = false;
        pending.detached = false;
        pending.redirected = false;
        pending.bash_only = false;
        pending.test = false;
        pending.tested = false;
        self.unread |= std::mem::take(&mut pending.disputed) && self.dialect == Dialect::Posix;
        let at = self.out.len();
        let empty = command.words.is_empty();
        let (function, coprocess) = command.declares();
        // Who calls a function, and with which input, is not followed.
        let called = (!empty && std::mem::take(&mut pending.function)) || function || coprocess;
        self.fills_process |= coprocess;
        let opens = std::mem::take(&mut pending.opens);
        if opens > 0 && self.dialect == Dialect::Posix {
            let open = pending.compound.get_or_insert(Compound {
                depth: 0,
                fed: false,
                called: false,
                input_from: at,
                output_from: at,
            });
            open.depth = open.depth.saturating_add(opens);
            open.fed |= command.piped || called;
            open.called |= called;
        }
        // The body of `function NAME` can start on a later line.
        pending.function |= function && opens == 0 && declared(&command.words).len() == 2;
        command.inherits = !command.own_input && (called || self.inherits(pending));
        let redirected = command.redirected_input;
        if !empty || !command.writes.is_empty() || !command.heredocs.is_empty() || command.uncertain
        {
            self.resolve_words(pending.start, Output::Argument(at));
            self.out.push(command);
        }
        if called {
            self.send(at, Output::Unknown);
        }
        if let Some(open) = pending.compound.as_mut().filter(|open| open.called) {
            self.send(open.output_from, Output::Unknown);
            open.output_from = self.out.len();
        }
        self.pipes += usize::from(piped_next);
        let pipe = if piped_next { self.pipes } else { 0 };
        let output = Output::Piped(self.out.len(), pipe);
        if piped_next {
            self.send(at, output);
        }
        if let Some(from) = pending.stage.take() {
            if redirected {
                self.feed(from);
            }
            if piped_next {
                self.send(from, output);
            }
        }
        let closes = std::mem::take(&mut pending.closes);
        if closes > 0 {
            let output = piped_next.then_some(output);
            self.close_compound(pending, closes, at, redirected, output);
        }
        pending.command.piped = piped_next;
        pending.command.pipe = pipe;
        pending.start = self.out.len();
    }

    /// The command at `at` started with `closes` words that each end a loop or
    /// condition.
    fn close_compound(
        &mut self,
        pending: &mut Pending,
        closes: usize,
        at: usize,
        redirected: bool,
        output: Option<Output>,
    ) {
        let Some(open) = &mut pending.compound else {
            return;
        };
        open.depth = open.depth.saturating_sub(closes);
        if redirected {
            self.feed(open.input_from);
            open.input_from = at;
        }
        let closed = open.depth == 0;
        if let Some(output) = output {
            // Where an inner one started is not kept.
            self.send(
                open.output_from,
                if closed { output } else { Output::Unknown },
            );
            open.output_from = at;
        }
        if closed {
            pending.compound = None;
        }
    }

    /// Lex the `(...)`, or `{...}`, that `open` just opened.
    pub(super) fn group(
        &mut self,
        open: char,
        pending: &mut Pending,
        depth: usize,
    ) -> Result<(), TooDeep> {
        let words = &pending.command.words;
        self.argument_group = open == '(' && !words.is_empty();
        let (function, coprocess) = pending.command.declares();
        let named = open == '(' && (declared(words).len() == 1 || function);
        let called = std::mem::take(&mut pending.function) || function || coprocess;
        self.uneven |= open == '{' && pending.bash_only && self.dialect == Dialect::Posix;
        let fed = self.fed;
        let entered = pending.command.piped || called;
        self.finish(pending, false);
        let from = self.out.len();
        self.fed = entered || self.inherits(pending);
        let shift = self.shift;
        // bash reads `((` as arithmetic, dash as two subshells.
        if shift == Shift::Heredoc && open == '(' && self.joined(0) == Some('(') {
            self.shift = Shift::Unknown;
        }
        self.sequence(Some(if open == '(' { ')' } else { '}' }), depth + 1)?;
        self.uneven |= self.unclosed && self.dialect == Dialect::Posix;
        self.shift = shift;
        self.fed = fed;
        if called {
            self.send(from, Output::Unknown);
        }
        pending.function = named && self.out.len() == from;
        pending.stage = Some(from);
        pending.start = self.out.len();
        Ok(())
    }

    /// Say what the substitutions from `from` on were a word of.
    pub(super) fn resolve_words(&mut self, from: usize, output: Output) {
        for command in self.out.iter_mut().skip(from) {
            if command.output == Output::Word {
                command.output = output;
            }
        }
    }

    /// Give every command from `from` on input nobody has seen.
    fn feed(&mut self, from: usize) {
        for command in self.out.iter_mut().skip(from) {
            command.inherits |= !command.own_input;
        }
    }

    /// Give every command from `from` on whose output still goes nowhere
    /// this destination.
    pub(super) fn send(&mut self, from: usize, output: Output) {
        for command in self.out.iter_mut().skip(from) {
            if command.output == Output::Shown {
                command.output = output;
            }
        }
    }
}

/// Follow no output: any of it may reach a command nobody has seen.
pub(super) fn forget_outputs(commands: &mut [Command]) {
    for command in commands {
        command.output = Output::Unknown;
    }
}
