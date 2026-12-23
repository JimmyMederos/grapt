//! Which commands a pipe or redirection reaches: groups, loops and function
//! bodies hand their input and output to every command inside them.
use super::{Command, Dialect, Lexer, Output, Pending, Shift, TooDeep};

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
    /// The first command whose input a redirection at its end could still set.
    input_from: usize,
    /// The same for a pipe at its end.
    output_from: usize,
}

/// A quoted `esac` ends no `case`, and a pattern can spell `fi`, so once one
/// is seen no closing word is trusted.
const NEVER_CLOSES: usize = usize::MAX / 2;

impl Pending {
    /// Track the reserved words of a command as `word` ends.
    pub(super) fn note_reserved(&mut self) {
        let text = self.word.text.as_str();
        if self.command.words.is_empty() {
            self.leading = Leading::Reserved;
            self.closes = !self.quoted_or_escaped && matches!(text, "fi" | "done" | "esac");
        }
        if self.leading == Leading::Argument {
            return;
        }
        match text {
            "if" | "while" | "until" => self.opens += 1,
            "for" | "select" => {
                self.opens += 1;
                self.leading = Leading::Argument;
            }
            "case" => {
                self.case = true;
                self.opens += NEVER_CLOSES;
                self.leading = Leading::Argument;
            }
            "coproc" | "function" => self.leading = Leading::Named,
            "then" | "do" | "else" | "elif" | "!" | "time" | "-p" | "--" => {}
            _ if self.leading == Leading::Named => {}
            _ => self.leading = Leading::Argument,
        }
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
        let at = self.out.len();
        let opens = std::mem::take(&mut pending.opens);
        if opens > 0 && self.dialect == Dialect::Posix {
            let open = pending.compound.get_or_insert(Compound {
                depth: 0,
                fed: false,
                input_from: at,
                output_from: at,
            });
            open.depth = open.depth.saturating_add(opens);
            open.fed |= command.piped;
        }
        command.inherits = !command.own_input && self.inherits(pending);
        let redirected = command.redirected_input;
        if !command.words.is_empty()
            || !command.writes.is_empty()
            || !command.heredocs.is_empty()
            || command.uncertain
        {
            self.out.push(command);
        }
        let output = Output::Piped(self.out.len());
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
        if std::mem::take(&mut pending.closes) {
            self.close_compound(pending, at, redirected, piped_next.then_some(output));
        }
        pending.command.piped = piped_next;
    }

    /// The command at `at` started with a word that ends a loop or condition.
    fn close_compound(
        &mut self,
        pending: &mut Pending,
        at: usize,
        redirected: bool,
        output: Option<Output>,
    ) {
        let Some(open) = &mut pending.compound else {
            return;
        };
        open.depth = open.depth.saturating_sub(1);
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
        let named = open == '(' && words.len() == 1;
        let function = std::mem::take(&mut pending.function)
            || words.first().is_some_and(|word| word.text == "function");
        let coprocess = words.first().is_some_and(|word| word.text == "coproc");
        let fed = self.fed;
        // Who calls a function, and with which input, is not followed.
        let entered = pending.command.piped || function || coprocess;
        self.finish(pending, false);
        let from = self.out.len();
        self.fed = entered || self.inherits(pending);
        let shift = self.shift;
        // bash reads `((` as arithmetic, dash as two subshells.
        if shift == Shift::Heredoc && open == '(' && self.joined(0) == Some('(') {
            self.shift = Shift::Unknown;
        }
        self.sequence(Some(if open == '(' { ')' } else { '}' }), depth + 1)?;
        self.shift = shift;
        self.fed = fed;
        if function || coprocess {
            self.send(from, Output::Unknown);
        }
        pending.function = named && self.out.len() == from;
        pending.stage = Some(from);
        Ok(())
    }

    /// Give every command from `from` on input nobody has seen.
    fn feed(&mut self, from: usize) {
        for command in self.out.iter_mut().skip(from) {
            command.inherits |= !command.own_input;
        }
    }

    /// Give every command from `from` on whose output still goes nowhere
    /// this destination.
    fn send(&mut self, from: usize, output: Output) {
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
