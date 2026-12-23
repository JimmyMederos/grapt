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

mod env_split;
mod git;
mod lexer;
mod prefix;
mod rules;
mod targets;
mod windows;
mod workspace;
mod wrappers;

pub use prefix::{posix_commands, simple_commands, CommandReading};

use lexer::{Command, Dialect, Word};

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
    &input[lexer::unfinished_start(input)..]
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
        dialects: EVERY_DIALECT,
    };
    let texts = analyzer.resource_texts(resource);
    let entered = analyzer.outside_cwd;
    texts.into_iter().find_map(|text| {
        analyzer.outside_cwd = entered;
        analyzer.text(&text, 0)
    })
}

/// Whether any command in a shell permission resource may take a file away
/// from its path or discard work. This is wider than [`classify`]: it reads
/// past the first danger, and counts the plain deletes and moves that stay
/// unasked by default but still ask under a stricter rule.
pub fn removes_files(resource: &str) -> bool {
    if opaque_resource(resource) {
        return true;
    }
    let mut analyzer = Analyzer {
        workspace: None,
        outside_cwd: false,
        reading: None,
        removal: Some(false),
        dialects: EVERY_DIALECT,
    };
    analyzer.resource_texts(resource).into_iter().any(|text| {
        // The flag keeps what a returned danger, being only the first, cannot.
        let _ = analyzer.text(&text, 0);
        analyzer.removal == Some(true)
    })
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
    dialects: &'static [Dialect],
}

const EVERY_DIALECT: &[Dialect] = &[Dialect::Posix, Dialect::PowerShell, Dialect::Cmd];

impl Analyzer {
    /// Whether the first danger answers the question being asked.
    fn first_danger_decides(&self) -> bool {
        self.reading.is_none() && self.removal != Some(false)
    }

    fn resource_texts(&mut self, resource: &str) -> Vec<String> {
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
                        segments.push(String::new());
                    }
                    line = rest;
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
        std::iter::once(whole).chain(segments).collect()
    }

    fn text(&mut self, text: &str, depth: usize) -> Option<Danger> {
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
        let mut found = None;
        for dialect in self.dialects.iter().copied() {
            let entered = self.outside_cwd;
            let Ok(commands) = lexer::lex(text, dialect) else {
                found = self.opaque();
                if self.first_danger_decides() {
                    return found;
                }
                continue;
            };
            for command in &commands {
                if self
                    .reading
                    .as_ref()
                    .is_some_and(|reading| reading.exhausted())
                {
                    return Some(Danger::Opaque);
                }
                if let Some(danger) = self.command(command, depth) {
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

    fn command(&mut self, command: &Command, depth: usize) -> Option<Danger> {
        let outside = command
            .writes
            .iter()
            .any(|target| self.outside_word(target));
        if outside && self.first_danger_decides() {
            return Some(Danger::OutsideWorkspace);
        }
        // Redirected writes are consequences beyond an argv prefix. Known
        // prefix restrictions still apply; a prefix alone cannot grant them.
        if !command.writes.is_empty() || command.redirected_input || command.uncertain {
            self.incomplete();
        }
        let danger = self.words(
            &command.words,
            command.piped || command.redirected_input,
            depth,
        );
        if outside {
            Some(Danger::OutsideWorkspace)
        } else {
            // An uncertain redirection or expansion leaves its program known,
            // so it asks without counting as a removal.
            let asks = command.uncertain && self.removal.is_none();
            danger.or(asks.then_some(Danger::Opaque))
        }
    }

    fn words(&mut self, words: &[Word], piped: bool, depth: usize) -> Option<Danger> {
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
        let (first, args) = words.split_first()?;
        // The destructive classifier deliberately keeps variables and globs
        // as text. Their runtime argv is unknown to a literal positive rule.
        // Quoted literals may conservatively ask as well across the dialects.
        if words
            .iter()
            .any(|word| word.dynamic || word.text.contains(['$', '%', '!', '*', '?', '[']))
        {
            self.incomplete();
        }
        if has_opaque_program(first) {
            if let Some(reading) = &mut self.reading {
                reading.record(words);
            }
            return self.opaque();
        }
        // cmd's leading `@` suppresses echo; it does not change the command.
        let name = program_name(first.text.trim_start_matches('@'));
        let wrapped = rules::wrapped(&name, args);
        self.check_completeness(&name, args, wrapped);
        let transparent = wrapped.is_some() || is_transparent_wrapper(&name);
        self.record_command_reading(first, words, &name, transparent);
        if name == "git" {
            self.record_git_subcommand(first, args);
        }
        let before = self.reading.as_ref().map(CommandReading::len);
        let result = self.dispatch_command(&name, args, wrapped, piped, depth);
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
        piped: bool,
        depth: usize,
    ) -> Option<Danger> {
        match name {
            "sudo" | "doas" | "su" | "pkexec" | "runas" | "gsudo" => Some(Danger::Privilege),
            "env" => self.env(args, piped, depth),
            "xargs" => self.fed(rules::xargs(args), depth),
            "parallel" => self.fed(rules::parallel(args), depth),
            "fd" | "fdfind" => {
                rules::fd_exec(args).and_then(|template| self.fed(Some(template), depth))
            }
            "find" => self.find(args, depth),
            "eval" if args.iter().any(|word| word.dynamic) => Some(Danger::PipedScript),
            "eval" | "watch" => self.eval_or_watch(name, args, depth),
            "iex" | "invoke-expression" => Some(Danger::PipedScript),
            "source" | "." => args
                .first()
                .is_some_and(|word| word.dynamic)
                .then_some(Danger::PipedScript),
            "cd" | "chdir" | "pushd" | "set-location" | "sl" | "push-location" => {
                let target = args.iter().find(|word| !word.text.starts_with('-'));
                if target.is_none_or(|word| self.outside_word(word)) {
                    self.outside_cwd = true;
                }
                None
            }
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "ash" | "fish" | "csh" | "tcsh" => {
                self.shell(name, args, piped, depth)
            }
            "pwsh" | "powershell" => self.powershell(args, piped, depth),
            "cmd" => self.cmd(args, piped, depth),
            // These Windows launch/control forms re-expand input or choose a
            // command boundary we do not model. Keep visible restrictions,
            // but never let a partial reading authorize the whole expression.
            "call" | "start" | "forfiles" => {
                self.incomplete();
                self.script(args, depth).or(Some(Danger::Opaque))
            }
            "if" | "for" if windows::control_flow(name, args) => self.opaque(),
            "python" | "python2" | "python3" | "py" | "perl" | "ruby" | "node" | "php" | "lua" => {
                let script = args.iter().find(|word| !word.text.starts_with('-'));
                let stdin = script.is_none_or(|word| word.text == "-");
                (args.iter().any(|word| word.dynamic) || (piped && stdin))
                    .then_some(Danger::PipedScript)
            }
            _ => self.fallback_command(name, args, wrapped, piped, depth),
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
        piped: bool,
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
                    self.text(&join(rest), depth + 1).or(Some(Danger::Opaque))
                }
                Some(rest) => self.words(rest, piped, depth + 1),
                None => Some(Danger::Opaque),
            }
        } else if let Some(danger) = rules::danger(name, args, piped) {
            Some(danger)
        } else {
            targets::write_targets(name, args)
                .iter()
                .any(|target| self.outside_word(target))
                .then_some(Danger::OutsideWorkspace)
        }
    }
}

/// The lookup key of a program word: its file name, lowercased, without a
/// Windows drive or executable suffix.
fn program_name(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    let name = lower.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = match name.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &name[2..],
        _ => name,
    };
    [".exe", ".cmd", ".bat", ".com"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name)
        .to_owned()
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

/// One literal cmd command, without expansion, redirection or sibling effects.
/// This is used only to prepare an explicitly approved native executable;
/// compound/ambiguous source must retain its ordinary shell execution path.
///
/// Returns its words after quote removal, to recognize the command, and the
/// text after its program name as written, to start it. Programs split and
/// expand that text by rules of their own, so the words cannot replace it.
pub fn literal_windows_command(source: &str) -> Option<(Vec<String>, &str)> {
    if source.len() > 65536
        || source.contains(['^', '%', '!', '\r', '\n'])
        || source.contains("\\\"")
        || !source.matches('"').count().is_multiple_of(2)
    {
        return None;
    }
    let mut quoted = false;
    for character in source.chars() {
        if character == '"' {
            quoted = !quoted;
        } else if character.is_control() && character != '\t'
            || !quoted && "&|<>(){};".contains(character)
        {
            return None;
        }
    }
    // cmd.exe separates words of its own commands at `,` and `=` too, but hands
    // a program its command line whole. Programs split only at blanks.
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut tail = "";
    let mut characters = source.char_indices().peekable();
    while let Some((at, character)) = characters.next() {
        match character {
            '"' if quoted && characters.peek().is_some_and(|(_, next)| *next == '"') => {
                return None
            }
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            ' ' | '\t' if !quoted => {
                if words.is_empty() && word.is_some() {
                    tail = source.split_at(at).1.trim_matches([' ', '\t']);
                }
                words.extend(word.take());
            }
            _ => word.get_or_insert_default().push(character),
        }
    }
    words.extend(word);
    (!words.is_empty()).then_some((words, tail))
}
