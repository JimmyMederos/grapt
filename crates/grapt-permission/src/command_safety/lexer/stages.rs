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

/// What a test is in the middle of. A `]]` there is text to bash, not its end.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Pattern {
    /// Nothing: a space or an operator ended it.
    #[default]
    Ended,
    /// After a `=~`, before its pattern.
    Awaited,
    /// The same after a `==`, `=` or `!=`.
    GlobAwaited,
    /// In the pattern of a `=~`, which can hold `|` and parentheses.
    Regex,
    /// Straight after a parenthesis like that of `@(a|b)`.
    Glob,
}

/// What the words of one command make of it, as far as they are read.
#[derive(Debug, Default)]
pub(super) struct Shape {
    pub leading: Leading,
    /// A word left a `[` open.
    pub subscript: bool,
    /// How many loops and conditions its words start.
    opens: usize,
    /// How many it starts with that end one.
    closes: usize,
    /// Its last word is the `]]` of a test.
    pub tested: bool,
    /// Its last word is `time`, whose options leave the next word reserved.
    timed: bool,
    /// It starts with a word dash takes for a program.
    pub bash_only: bool,
    pub redirected: bool,
    /// `&>` redirects both outputs in bash. In dash its `&` ends the command
    /// and any words that follow are another one.
    pub detached: bool,
    /// Words since its `for` or `select`, or 0 past the place where a `do`
    /// could still follow the name.
    header: usize,
    /// Its last word is the `in` of a `case`.
    patterns: bool,
    /// Its words hold a command that would be read as arguments, or that only
    /// some shells read.
    pub disputed: bool,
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
        // Quoting or substituting any part of it makes a reserved word an
        // ordinary one.
        let plain = !self.quoted_or_escaped && !self.word.dynamic;
        let closed = self.closed();
        let operator = self.operator();
        let shape = &mut self.shape;
        let tested = std::mem::take(&mut shape.tested);
        let timed = std::mem::take(&mut shape.timed);
        let patterns = std::mem::take(&mut shape.patterns);
        if self.testing && plain && text == "]]" {
            if self.test_group || self.pattern != Pattern::Ended {
                shape.disputed = true;
                return;
            }
            self.testing = false;
            shape.tested = true;
            // What looked like one compared two words.
            shape.redirected = false;
            shape.leading = Leading::Argument;
            return;
        }
        // Nor is a word reserved after a redirection.
        if shape.redirected && !self.testing {
            shape.leading = Leading::Argument;
            return;
        }
        let ends = plain && matches!(text, "fi" | "done" | "esac");
        let closing = ends && !self.testing;
        if let Some(awaited) = operator {
            self.pattern = awaited;
        }
        let resumes = plain && matches!(text, "then" | "do" | "else" | "elif");
        // Such a word is still reserved after these, and starts a command
        // that would be read as their arguments.
        shape.disputed |= (closed && resumes)
            || (tested && closing)
            || (patterns && ends)
            // To dash it ends what is open here, and to bash it is a word.
            || (self.testing && ends && count == 0 && self.compound.is_some())
            || (shape.header == 2 && plain && text == "do");
        shape.closes += usize::from(closing && shape.closes == count);
        shape.patterns = self.case && plain && text == "in";
        shape.header = match shape.header {
            1 => 2,
            _ => 0,
        };
        if shape.leading == Leading::Argument {
            return;
        }
        match text {
            _ if !plain && shape.leading == Leading::Named => {}
            _ if !plain => shape.leading = Leading::Argument,
            _ if is_condition(text) => shape.opens += 1,
            "for" | "select" => {
                shape.opens += 1;
                shape.header = 1;
                shape.leading = Leading::Argument;
            }
            "case" => {
                self.case = true;
                shape.opens += NEVER_CLOSES;
                shape.leading = Leading::Argument;
            }
            "[[" => {
                self.testing = true;
                shape.leading = Leading::Argument;
            }
            "coproc" | "function" => {
                shape.bash_only = true;
                shape.leading = Leading::Named;
            }
            "time" => {
                shape.bash_only = true;
                shape.timed = true;
            }
            "-p" if timed => shape.timed = true,
            "--" if timed => {}
            _ if is_introduction(text) || shape.leading == Leading::Named => {}
            _ => shape.leading = Leading::Argument,
        }
    }

    /// The pattern that follows if the word so far is the operator of a test.
    fn operator(&self) -> Option<Pattern> {
        let quoted = self.quoted_or_escaped || self.word.dynamic;
        // Glued to a pattern, it is part of it.
        let glued = matches!(self.pattern, Pattern::Regex | Pattern::Glob);
        match self.word.text.as_str() {
            _ if !self.testing || quoted || glued => None,
            "=~" => Some(Pattern::Awaited),
            "==" | "=" | "!=" => Some(Pattern::GlobAwaited),
            _ => None,
        }
    }

    /// End the word before a space, and the pattern it stands in.
    pub(super) fn end_pattern(&mut self) {
        let before = self.pattern;
        let awaited = matches!(before, Pattern::Awaited | Pattern::GlobAwaited);
        let read = self.started || !awaited;
        // It can also be the word another one compares: `[[ == =~ a ]]`.
        let operator = self.started && self.operator().is_some();
        self.end_word();
        if before != Pattern::Ended && read && !operator {
            self.pattern = Pattern::Ended;
        }
    }

    /// What the test is in once the parenthesis that starts here is closed.
    /// `glued` when it follows a word without a space.
    pub(super) fn pattern_after_group(&self, glued: bool) -> Pattern {
        let words = self.command.words.iter().rev();
        let mut term = words
            .map(|word| word.text.as_str())
            .take_while(|word| *word != "[[");
        match self.pattern {
            _ if !self.testing => Pattern::Ended,
            Pattern::Awaited | Pattern::Regex => Pattern::Regex,
            // Where a term starts it only groups others.
            _ if !glued && term.all(|word| word == "!") => Pattern::Ended,
            _ => Pattern::Glob,
        }
    }

    /// The words so far end a loop, condition or test, so a `}` can follow.
    pub(super) fn closed(&self) -> bool {
        let closes = self.shape.closes;
        self.shape.tested || (closes > 0 && closes == self.command.words.len())
    }

    /// The last word would not be reserved, or not end the test, with another
    /// character at its end.
    pub(super) fn ends_reserved(&self) -> bool {
        let shape = &self.shape;
        let reserved = shape.leading != Leading::Argument && !self.command.words.is_empty();
        self.testing || shape.patterns || reserved || self.closed()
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
    /// Refuse a separator that in an open test is an error to bash, while dash
    /// runs what follows it.
    pub(super) fn refuse_in_test(&mut self, pending: &Pending) {
        self.unread |= pending.testing && !pending.test_group && self.dialect == Dialect::Posix;
    }

    /// Whether `pending` reads input that was given to what it stands in.
    pub(super) fn inherits(&self, pending: &Pending) -> bool {
        self.fed || pending.compound.as_ref().is_some_and(|open| open.fed)
    }

    pub(super) fn finish(&mut self, pending: &mut Pending, piped_next: bool) {
        pending.end_word();
        let mut command = std::mem::take(&mut pending.command);
        let shape = std::mem::take(&mut pending.shape);
        self.unread |= shape.disputed && self.dialect == Dialect::Posix;
        let at = self.out.len();
        let empty = command.words.is_empty();
        let (function, coprocess) = command.declares();
        // Who calls a function, and with which input, is not followed.
        let called = (!empty && std::mem::take(&mut pending.function)) || function || coprocess;
        self.fills_process |= coprocess;
        if shape.opens > 0 && self.dialect == Dialect::Posix {
            let open = pending.compound.get_or_insert(Compound {
                depth: 0,
                fed: false,
                called: false,
                input_from: at,
                output_from: at,
            });
            open.depth = open.depth.saturating_add(shape.opens);
            open.fed |= command.piped || called;
            open.called |= called;
        }
        // The body of `function NAME` can start on a later line.
        pending.function |= function && shape.opens == 0 && declared(&command.words).len() == 2;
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
        if shape.closes > 0 {
            let output = piped_next.then_some(output);
            self.close_compound(pending, shape.closes, at, redirected, output);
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
        if open == '{' && self.dialect == Dialect::Posix {
            self.uneven |= pending.shape.bash_only;
            self.unread |= pending.testing;
        }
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
        self.testing = open == '(' && pending.testing;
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
