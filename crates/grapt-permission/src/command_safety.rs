//! Destructive shell command classification for the `maintainer` preset.
//!
//! `maintainer` runs commands unasked (decided 2026-10-07), except a command
//! that could destroy work or reach past the Session's workspace: those ask.
//! The classifier reads the permission resource a shell call is decided on,
//! including a terminal's `workdir:` and `stdin:` lines, and answers which
//! [`Danger`] a command could cause, or `None`.
//!
//! It never runs anything and never decides on its own: a configured or
//! approved `allow` still lifts its `ask` (see `preset`). It is a guard
//! against accidents, not a sandbox: an interpreter given code (`python -c`)
//! or a script file is not read.
//!
//! The wrapper unwrapping (`sudo`, `env`, shells' `-c`), the forced `rm`
//! flags, cmd's `del`/`rd` flags and PowerShell's forced deletes (Apache-2.0,
//! Copyright 2025 OpenAI). Modified by Grapt: a dependency-free lexer read under all three dialects
//! replaces tree-sitter, and asking also covers recursive deletes, Git
//! replaces tree-sitter, and asking also covers recursive deletes, Git
//! discards, disks, recursive ownership, outside writes and piped scripts.

mod dialect;
mod env_split;
mod git;
mod heredoc;
mod interpreters;
mod lexer;
mod prefix;
mod rules;
mod targets;
mod unfinished;
mod windows;
mod workspace;
mod wrappers;

pub use dialect::ShellDialect;
pub use prefix::{posix_commands, simple_commands, CommandReading};
pub use windows::literal_windows_command;

use dialect::{program_name, ShellDialect as Dialect};
use heredoc::Heredoc;
use lexer::{Command, Keys, Word};

/// Why a command asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Danger {
    /// A recursive, forced or mass delete.
    Delete,
    /// A Git command that discards commits, changes or remote history.
    Git,
    /// A disk, partition, boot or power command.
    Disk,
    /// A recursive change of permissions or ownership.
    Permissions,
    /// A write, move or delete outside the Session's workspace.
    OutsideWorkspace,
    /// A script fetched or produced at run time handed to an interpreter.
    PipedScript,
    /// Running as another, usually more privileged, user.
    Privilege,
    /// Too long or too nested to read, or deliberately encoded.
    Opaque,
    /// A command whose words come partly from input the check cannot read,
    /// as `xargs`, `parallel`, `fd -x` and `find -execdir` build them.
    Fed,
}

impl Danger {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Delete => "recursive or forced delete",
            Self::Git => "Git command that discards work",
            Self::Disk => "disk, boot or power command",
            Self::Permissions => "recursive permission or ownership change",
            Self::OutsideWorkspace => "write outside the workspace",
            Self::PipedScript => "generated script run by an interpreter",
            Self::Privilege => "command run as another user",
            Self::Opaque => "command too complex to check",
            Self::Fed => "command built from input it has not seen",
        }
    }

    /// Whether a command with this danger may remove files or discard work. A
    /// command this module could not read is never known to keep them.
    fn may_remove(self) -> bool {
        match self {
            Self::Delete
            | Self::Git
            | Self::Disk
            | Self::PipedScript
            | Self::Privilege
            | Self::Opaque
            | Self::Fed => true,
            Self::Permissions | Self::OutsideWorkspace => false,
        }
    }
}

/// Resources longer than this are not read; they ask.
const MAX_RESOURCE_BYTES: usize = 1024 * 1024;
/// Text read in all for one resource. Every nested command text is read again
/// in each dialect, so deep nesting would multiply without it.
const MAX_READ_BYTES: usize = 16 * MAX_RESOURCE_BYTES;
/// What reading even a short text counts as.
const MIN_READ_BYTES: usize = 256;
/// Interpreter and wrapper nesting checked before a command asks.
const MAX_DEPTH: usize = 8;
/// Labels a terminal resource puts before its metadata and input lines.
const LABELS: [&str; 6] = [
    "workdir: ",
    "shell: ",
    "login: ",
    "terminal: ",
    "stdin: ",
    "stdin line: ",
];
/// Labels whose text is also read on its own: terminal input arrives in
/// pieces, so a piece is read alone and joined to the unfinished line before it.
const SEGMENTS: [&str; 2] = ["stdin: ", "stdin line: "];
/// A resource line saying earlier terminal input is unknown: too long to
/// keep, or delivered uncertainly.
pub const UNREAD_INPUT: &str = "stdin unread";

/// The unfinished end of input typed into a terminal: what follows the last
/// line end that a POSIX shell, PowerShell and cmd all read as ending a
/// command line. Text continued by `\`, `` ` `` or `^`, or by an open quote,
/// stays unfinished, so the input completing it is read joined to it.
pub fn unfinished_line(input: &str) -> &str {
    &input[unfinished::unfinished_start(input)..]
}

/// Classify a shell permission resource. `workspace` is the Session's
/// directory; without one, every absolute write target is outside.
pub fn classify(resource: &str, workspace: Option<&str>) -> Option<Danger> {
    // Line-editing keys (backspace, Ctrl-U, escape sequences) can rewrite
    // what a terminal runs; only Enter, Tab, Ctrl-C and Ctrl-D are read.
    if opaque_resource(resource) {
        return Some(Danger::Opaque);
    }
    let mut analyzer = Analyzer {
        workspace: workspace.map(workspace::normalize),
        outside_cwd: false,
        reading: None,
        removal: None,
        dialect: Dialect::Posix,
        dialects: Dialect::EVERY,
        tails: Vec::new(),
        left: MAX_READ_BYTES,
        fed: false,
        keys: Keys::Refused,
    };
    let texts = analyzer.resource_texts(resource);
    let entered = analyzer.outside_cwd;
    texts.into_iter().find_map(|(text, keys)| {
        analyzer.outside_cwd = entered;
        analyzer.keys = keys;
        analyzer.text(&text, 0)
    })
}

/// Whether any command in a shell permission resource may take a file away
/// from its path or discard work. This is wider than [`classify`]: it reads
/// past the first danger, and counts the plain deletes and moves that stay
/// unasked by default but still ask under a stricter rule. The text is read
/// as the host's default shell reads it.
pub fn removes_files(resource: &str) -> bool {
    removes_files_in(resource, Some(ShellDialect::host_default()))
}

/// [`removes_files`] for the shell that will run the command, and for the
/// shells that command starts in turn. Take `dialect` from the program to be
/// started: a `shell:` line in `resource` may be part of the command. `None`,
/// an unknown shell, counts a removal any dialect reads.
pub fn removes_files_in(resource: &str, dialect: Option<ShellDialect>) -> bool {
    if opaque_resource(resource) {
        return true;
    }
    let mut analyzer = Analyzer {
        workspace: None,
        outside_cwd: false,
        reading: None,
        removal: Some(false),
        dialect: Dialect::Posix,
        dialects: dialect.map_or(Dialect::EVERY, Dialect::alone),
        tails: Vec::new(),
        left: MAX_READ_BYTES,
        fed: false,
        keys: Keys::Refused,
    };
    let texts = analyzer.resource_texts(resource);
    texts.into_iter().any(|(text, keys)| {
        analyzer.keys = keys;
        // The flag keeps what a returned danger, being only the first, cannot.
        let _ = analyzer.text(&text, 0);
        analyzer.removal == Some(true)
    })
}

/// One command line whose words are exactly `argv`, as a POSIX shell reads it.
/// Joining with blanks alone would turn `sh -c 'a b'` into `sh -c a b`.
pub fn quoted_argv(argv: &[String]) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-./:=,+@".contains(c);
    let quoted = argv.iter().map(|word| {
        if !word.is_empty() && word.chars().all(plain) {
            word.clone()
        } else {
            format!("'{}'", word.replace('\'', r#"'"'"'"#))
        }
    });
    quoted.collect::<Vec<_>>().join(" ")
}

fn opaque_resource(resource: &str) -> bool {
    resource.len() > MAX_RESOURCE_BYTES
        || resource.split('\n').any(|line| line == UNREAD_INPUT)
        || resource
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t' | '\u{3}' | '\u{4}'))
}

struct Analyzer {
    workspace: Option<String>,
    /// A `cd` or terminal directory left the workspace: relative paths are outside.
    outside_cwd: bool,
    reading: Option<CommandReading>,
    /// Set while [`removes_files`] looks for a removal: whether one was found.
    removal: Option<bool>,
    /// The dialect the command at hand was split under.
    dialect: Dialect,
    dialects: &'static [Dialect],
    /// What cmd handed on to the shells the line at hand starts.
    tails: Vec<windows::Tail>,
    /// How much more text is read before the resource counts as opaque.
    left: usize,
    /// The shell that reads the text at hand is given input nobody has seen,
    /// and the commands in that text read it too.
    fed: bool,
    keys: Keys,
}

/// What a command reads on its standard input.
#[derive(Debug, Clone, Copy)]
struct Stdin<'a> {
    /// Another command's output, or a file: nobody has seen it.
    generated: bool,
    /// That input is the command's own, not that of a group around it.
    direct: bool,
    /// Shells the command starts read it too.
    nested: bool,
    heredocs: &'a [Heredoc],
    /// What the command writes may be run: see [`interpreters::sent_on`].
    sent_on: bool,
}

impl Stdin<'_> {
    const GENERATED: Self = Self {
        generated: true,
        direct: true,
        nested: true,
        heredocs: &[],
        sent_on: false,
    };
}

impl Analyzer {
    /// Whether the first danger answers the question being asked.
    fn first_danger_decides(&self) -> bool {
        self.reading.is_none() && self.removal != Some(false)
    }

    fn resource_texts(&mut self, resource: &str) -> Vec<(String, Keys)> {
        let mut typed = false;
        let mut whole = String::with_capacity(resource.len());
        let mut segments = vec![String::new()];
        for line in resource.split('\n') {
            let mut line = line;
            for label in LABELS {
                if let Some(rest) = line.strip_prefix(label) {
                    // A forged `workdir:` line can only make reading stricter.
                    if label == "workdir: " && self.outside(rest) {
                        self.outside_cwd = true;
                    }
                    if SEGMENTS.contains(&label) {
                        typed = true;
                        segments.push(String::new());
                    }
                    // Windows resolves every directory and program to a
                    // verbatim path. Its `?` is a prefix, never a pattern.
                    line = match label {
                        "workdir: " | "shell: " => workspace::without_verbatim_prefix(rest),
                        _ => rest,
                    };
                }
            }
            whole.push_str(line);
            whole.push('\n');
            if let Some(segment) = segments.last_mut() {
                segment.push_str(line);
                segment.push('\n');
            }
        }
        // Read whole, so continued lines join, and each segment alone, so an
        // unclosed quote in one cannot hide the next.
        let mut texts: Vec<_> = std::iter::once(whole).chain(segments).collect();
        // Dropping a label inside a here-document could end it early.
        if resource.contains("<<") {
            texts.push(resource.to_owned());
        }
        if !typed {
            return texts.into_iter().map(|t| (t, Keys::Refused)).collect();
        }
        // The shell may read a pipe, not a terminal, and the label itself may
        // be part of the command.
        let exact = if resource.contains(['\r', '\u{3}', '\u{4}']) {
            let texts = texts.iter().cloned().chain([resource.to_owned()]);
            texts.map(|text| (text, Keys::Text)).collect()
        } else {
            Vec::new()
        };
        // A terminal turns Enter into a line end before any shell reads it, also
        // inside quotes and here-documents.
        let typed = texts.into_iter().map(|text| {
            let text = if text.contains('\r') {
                text.replace('\r', "\n")
            } else {
                text
            };
            (text, Keys::Typed)
        });
        typed.chain(exact).collect()
    }

    fn text(&mut self, text: &str, depth: usize) -> Option<Danger> {
        let keys = self.keys;
        // A script is an argument or a body: only the first shell is typed to.
        if depth > 0 {
            self.keys = match keys {
                Keys::Typed => Keys::Refused,
                Keys::Text => Keys::Script,
                keys => keys,
            };
        }
        let found = self.same_text(text, depth);
        self.keys = keys;
        found
    }

    /// [`Self::text`], for a part of the text at hand.
    fn same_text(&mut self, text: &str, depth: usize) -> Option<Danger> {
        if depth > MAX_DEPTH {
            return self.opaque();
        }
        if self
            .reading
            .as_mut()
            .is_some_and(|reading| !reading.visit())
        {
            return Some(Danger::Opaque);
        }
        let outer = self.dialect;
        let tails = std::mem::take(&mut self.tails);
        let found = self.read_text(text, depth);
        self.dialect = outer;
        self.tails = tails;
        found
    }

    fn read_text(&mut self, text: &str, depth: usize) -> Option<Danger> {
        let mut found = None;
        let misread = |dialect: &Dialect| self.removal.is_some() && dialect.misreads(text);
        let dialects = if self.dialects.iter().any(misread) {
            Dialect::EVERY.to_vec()
        } else {
            self.dialects.to_vec()
        };
        for dialect in dialects {
            let Some(left) = self.left.checked_sub(text.len() + MIN_READ_BYTES) else {
                return self.opaque();
            };
            self.left = left;
            let entered = self.outside_cwd;
            let Ok(commands) = lexer::lex(text, dialect, self.fed, self.keys) else {
                found = self.opaque();
                if self.first_danger_decides() {
                    return found;
                }
                continue;
            };
            let sent_on = interpreters::sent_on(&commands);
            for (at, command) in commands.iter().enumerate() {
                // The names a cmd `for` loops over are data, never a command.
                if self.removal.is_some() && windows::is_pattern_set(&commands, at) {
                    continue;
                }
                self.dialect = dialect;
                if self
                    .reading
                    .as_ref()
                    .is_some_and(|reading| reading.exhausted())
                {
                    return Some(Danger::Opaque);
                }
                if let Some(danger) = self.command(command, sent_on[at], depth) {
                    if self.first_danger_decides() && danger != Danger::Opaque {
                        return Some(danger);
                    }
                    if matches!(danger, Danger::Opaque | Danger::PipedScript) {
                        self.incomplete();
                    }
                    found = found.or(Some(danger));
                }
            }
            self.outside_cwd = entered;
            if let Some(danger) = self.tails(text, depth) {
                if self.first_danger_decides() && danger != Danger::Opaque {
                    return Some(danger);
                }
                found = found.or(Some(danger));
            }
        }
        found
    }

    /// Read the command text a shell is started with. Looking for removals,
    /// or where cmd handed the line at hand to a shell it is known to start, it
    /// is read as that shell reads it; `None` is a shell with rules of its
    /// own, read under every dialect.
    fn nested_text(
        &mut self,
        dialect: Option<Dialect>,
        text: &str,
        depth: usize,
    ) -> Option<Danger> {
        if self.removal.is_none() && self.dialects == Dialect::EVERY {
            return self.text(text, depth + 1);
        }
        let inner = dialect.map_or(Dialect::EVERY, Dialect::alone);
        let outer = std::mem::replace(&mut self.dialects, inner);
        let found = self.text(text, depth + 1);
        self.dialects = outer;
        found
    }

    /// Read here-documents as the commands of the program `name` they are
    /// given to, or of one nothing is known about.
    fn heredocs(&mut self, name: &str, heredocs: &[Heredoc], depth: usize) -> Option<Danger> {
        let dialect = match name {
            "fish" | "csh" | "tcsh" => None,
            _ => Some(Dialect::from_name(name).unwrap_or(Dialect::Posix)),
        };
        let mut found = None;
        for heredoc in heredocs {
            let mut danger = self.nested_text(dialect, &heredoc.body, depth);
            if heredoc.dynamic {
                self.note_removal(true);
                danger = danger.or(Some(Danger::PipedScript));
            }
            if danger.is_some() && self.first_danger_decides() {
                return danger;
            }
            found = found.or(danger);
        }
        found
    }

    fn opaque(&mut self) -> Option<Danger> {
        self.incomplete();
        self.note_removal(true);
        Some(Danger::Opaque)
    }

    fn note_removal(&mut self, removes: bool) {
        if let Some(found) = &mut self.removal {
            *found |= removes;
        }
    }

    fn incomplete(&mut self) {
        if let Some(reading) = &mut self.reading {
            reading.incomplete();
        }
    }

    fn command(&mut self, command: &Command, sent_on: bool, depth: usize) -> Option<Danger> {
        let outside = command
            .writes
            .iter()
            .any(|target| self.outside_word(target));
        if outside && self.first_danger_decides() {
            return Some(Danger::OutsideWorkspace);
        }
        // Redirected writes are consequences beyond an argv prefix. Known
        // prefix restrictions still apply; a prefix alone cannot grant them.
        if !command.writes.is_empty()
            || !command.heredocs.is_empty()
            || command.redirected_input
            || command.uncertain
        {
            self.incomplete();
        }
        if command.unread || (command.uneven && self.removal.is_some()) {
            return self.opaque();
        }
        let stdin = Stdin {
            generated: command.piped || command.redirected_input || command.inherits,
            direct: command.piped || command.redirected_input,
            nested: true,
            heredocs: &command.heredocs,
            sent_on,
        };
        let danger = self.words(&command.words, stdin, depth);
        if outside {
            Some(Danger::OutsideWorkspace)
        } else {
            // An uncertain redirection or expansion leaves its program known,
            // so it asks without counting as a removal.
            let asks = command.uncertain && self.removal.is_none();
            danger.or(asks.then_some(Danger::Opaque))
        }
    }

    fn words(&mut self, words: &[Word], stdin: Stdin<'_>, depth: usize) -> Option<Danger> {
        if depth > MAX_DEPTH {
            return self.opaque();
        }
        let start = words
            .iter()
            .position(|word| !is_assignment(&word.text))
            .unwrap_or(words.len());
        // An assignment can install executable startup input (BASH_ENV,
        // loader hooks, and others) before the visible argv is evaluated.
        if start > 0 {
            self.incomplete();
        }
        let words = &words[start..];
        // A group's here-document reaches every command inside it.
        let Some((first, args)) = words.split_first() else {
            return self.heredocs("", stdin.heredocs, depth);
        };
        // The destructive classifier deliberately keeps variables and globs
        // as text. Their runtime argv is unknown to a literal positive rule.
        // Quoted literals may conservatively ask as well across the dialects.
        if words
            .iter()
            .any(|word| word.dynamic || word.text.contains(['$', '%', '!', '*', '?', '[']))
        {
            self.incomplete();
        }
        // `[[` still asks, but a test takes nothing away.
        let only_tests = self.removal.is_some() && first.text == "[[";
        if has_opaque_program(first) && !only_tests {
            if let Some(reading) = &mut self.reading {
                reading.record(words);
            }
            return self.opaque();
        }
        // cmd's leading `@` suppresses echo; it does not change the command.
        let name = program_name(first.text.trim_start_matches('@'));
        if self.dialect == Dialect::Cmd && self.reading.is_none() {
            self.tails.extend(windows::Tail::of_shell(&name, first));
        }
        let wrapped = rules::wrapped(&name, args);
        self.check_completeness(&name, args, wrapped);
        let transparent = wrapped.is_some() || is_transparent_wrapper(&name);
        self.record_command_reading(first, words, &name, transparent);
        if name == "git" {
            self.record_git_subcommand(first, args);
        }
        let before = self.reading.as_ref().map(CommandReading::len);
        let fed = std::mem::replace(&mut self.fed, stdin.generated && stdin.nested);
        let mut result = self.dispatch_command(&name, args, wrapped, stdin, depth);
        self.fed = fed;
        // A wrapper hands its input to the command it runs, read above.
        let keeps = interpreters::takes_data(&name)
            && (!stdin.sent_on || interpreters::reads_own_code(&name, args));
        if wrapped.is_none() && name != "env" && !keeps {
            result = result.or(self.heredocs(&name, stdin.heredocs, depth));
        }
        if matches!(result, Some(Danger::Opaque | Danger::PipedScript))
            || (transparent
                && before.is_some()
                && before == self.reading.as_ref().map(CommandReading::len))
        {
            self.incomplete();
        }
        self.note_removal(rules::removes(&name, args) || result.is_some_and(Danger::may_remove));
        result
    }

    fn check_completeness(&mut self, name: &str, args: &[Word], wrapped: Option<Option<&[Word]>>) {
        // These forms execute script text or control flow whose complete
        // runtime argv this classifier does not promise to enumerate.
        if is_script_or_control_flow(name) {
            self.incomplete();
        }
        if wrapped.is_some_and(|rest| {
            rest.is_none_or(|rest| !prefix::wrapper_options_known(name, args, rest))
        }) {
            self.incomplete();
        }
    }

    fn record_command_reading(
        &mut self,
        first: &Word,
        words: &[Word],
        name: &str,
        transparent: bool,
    ) {
        if let Some(reading) = &mut self.reading {
            if first.dynamic {
                reading.incomplete();
            }
            // A path, suffix or case-folded wrapper is an extra invocation,
            // not an implicit grant for a different literal program name.
            if !transparent || first.text != name {
                reading.record(words);
            } else if matches!(name, "env" | "setsid" | "chroot" | "wsl") {
                reading.restrict(words);
            }
        }
    }

    fn record_git_subcommand(&mut self, first: &Word, args: &[Word]) {
        let Some(reading) = &mut self.reading else {
            return;
        };
        match git::literal_command(args) {
            Ok(parsed) if !parsed.globals.is_empty() && !parsed.args.is_empty() => {
                // The invocation and the effective Git subcommand both carry
                // restrictions. A resource-changing global option needs its
                // own decision before it can act on a different repository.
                if !git::prefix_globals_safe(parsed.globals) {
                    reading.incomplete();
                }
                let mut command = vec![first.clone()];
                command.extend_from_slice(parsed.args);
                reading.restrict(&command);
            }
            Ok(_) => {}
            Err(_) => reading.incomplete(),
        }
    }

    fn dispatch_command(
        &mut self,
        name: &str,
        args: &[Word],
        wrapped: Option<Option<&[Word]>>,
        stdin: Stdin<'_>,
        depth: usize,
    ) -> Option<Danger> {
        match name {
            "sudo" | "doas" | "su" | "pkexec" | "runas" | "gsudo" => Some(Danger::Privilege),
            "env" => self.env(args, stdin, depth),
            // Without its value `-I` is an error that runs nothing. PowerShell and
            // cmd readings end `xargs -I{} ...` here, at the brace.
            "xargs" if self.removal.is_some() && rules::xargs_lacks_replace(args) => None,
            "xargs" => {
                let template = rules::xargs(args);
                let fixed = template.is_some_and(|template| {
                    rules::feeds_only_arguments(&args[..args.len() - template.len()])
                });
                self.fed(template, fixed, depth)
            }
            "parallel" => self.fed(rules::parallel(args), false, depth),
            "fd" | "fdfind" if rules::fd_runs(args) => self.fed(rules::fd_exec(args), false, depth),
            "find" => self.find(args, depth),
            "eval" | "watch" if args.iter().any(|word| word.dynamic) => Some(Danger::PipedScript),
            "eval" | "watch" => self.eval_or_watch(name, args, depth),
            "trap" => match rules::after_options(args, &rules::Spec::short("lpP", "")) {
                Some([body, ..]) if body.dynamic => Some(Danger::PipedScript),
                Some([body, ..]) if body.text != "-" => self.text(&body.text, depth + 1),
                Some(_) => None,
                None => Some(Danger::Opaque),
            },
            "iex" | "invoke-expression" => Some(Danger::PipedScript),
            "source" | "." => args
                .iter()
                .any(|word| word.dynamic || (stdin.generated && rules::names_stdin(&word.text)))
                .then_some(Danger::PipedScript),
            "cd" | "chdir" | "pushd" | "set-location" | "sl" | "push-location" => {
                let target = args.iter().find(|word| !word.text.starts_with('-'));
                if target.is_none_or(|word| self.outside_word(word)) {
                    self.outside_cwd = true;
                }
                None
            }
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "ash" | "fish" | "csh" | "tcsh" => {
                self.shell(name, args, stdin, depth)
            }
            "pwsh" | "powershell" => self.powershell(args, stdin, depth),
            "cmd" => self.cmd(args, stdin, depth),
            "call" | "start" | "start-process" | "saps" | "forfiles" => self.launch(args, depth),
            "if" | "for" if windows::control_flow(name, args) || self.reads_if(name) => {
                self.control(name, args, stdin, depth)
            }
            "python" | "python2" | "python3" | "py" | "perl" | "ruby" | "node" | "php" | "lua" => {
                interpreters::runs_generated(name, args, stdin).then_some(Danger::PipedScript)
            }
            _ => self.fallback_command(name, args, wrapped, stdin, depth),
        }
    }

    fn eval_or_watch(&mut self, name: &str, args: &[Word], depth: usize) -> Option<Danger> {
        let spec = if name == "eval" {
            rules::Spec::NONE
        } else {
            WATCH_SPEC
        };
        match rules::after_options(args, &spec) {
            Some(script) => {
                if name == "watch" && !prefix::wrapper_options_known(name, args, script) {
                    self.incomplete();
                }
                self.text(&join(script), depth + 1)
            }
            None => Some(Danger::Opaque),
        }
    }

    fn fallback_command(
        &mut self,
        name: &str,
        args: &[Word],
        wrapped: Option<Option<&[Word]>>,
        stdin: Stdin<'_>,
        depth: usize,
    ) -> Option<Danger> {
        if let Some(rest) = wrapped {
            match rest {
                Some(rest) if rest.is_empty() && matches!(name, "chroot" | "wsl") => self.opaque(),
                Some(rest)
                    if name == "wsl"
                        && !args[..args.len() - rest.len()]
                            .iter()
                            .any(|option| matches!(option.text.as_str(), "-e" | "--exec")) =>
                {
                    self.note_removal(true);
                    self.text(&join(rest), depth + 1).or(Some(Danger::Opaque))
                }
                Some(rest) => self.words(rest, stdin, depth + 1),
                None => Some(Danger::Opaque),
            }
        } else if let Some(danger) = rules::danger(name, args, stdin.direct) {
            Some(danger)
        } else {
            targets::write_targets(name, args)
                .iter()
                .any(|target| self.outside_word(target))
                .then_some(Danger::OutsideWorkspace)
        }
    }
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
    })
}

const WATCH_SPEC: rules::Spec = rules::Spec {
    flags: "bcdeghptwx",
    valued: "nq",
    long_flags: &[
        "beep",
        "color",
        "no-color",
        "differences",
        "errexit",
        "chgexit",
        "precise",
        "no-title",
        "no-wrap",
        "exec",
    ],
    long_valued: &["interval", "equexit"],
};

fn has_opaque_program(first: &Word) -> bool {
    first.dynamic
        || (!matches!(first.text.as_str(), "[" | "!")
            && first.text.contains(['$', '%', '!', '*', '?', '[']))
        || windows::attached_command(&first.text)
}

fn is_script_or_control_flow(name: &str) -> bool {
    matches!(
        name,
        "source"
            | "."
            | "python"
            | "python2"
            | "python3"
            | "py"
            | "perl"
            | "ruby"
            | "node"
            | "php"
            | "lua"
            | "if"
            | "then"
            | "elif"
            | "else"
            | "fi"
            | "for"
            | "while"
            | "until"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "function"
            | "select"
            | "foreach"
            | "switch"
            | "try"
            | "catch"
            | "finally"
            | "trap"
    )
}

fn is_transparent_wrapper(name: &str) -> bool {
    matches!(
        name,
        "env"
            | "sh"
            | "bash"
            | "zsh"
            | "dash"
            | "ksh"
            | "mksh"
            | "ash"
            | "fish"
            | "csh"
            | "tcsh"
            | "pwsh"
            | "powershell"
            | "cmd"
            | "eval"
            | "watch"
            | "xargs"
    )
}

fn join(words: &[Word]) -> String {
    words
        .iter()
        .map(|word| word.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
#[path = "command_safety/tests.rs"]
mod tests;
