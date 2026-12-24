//! Wrapper and subshell analyzers (`env`, `find`, `xargs`/`parallel`/`fd`, POSIX shells, PowerShell).
use super::{
    dialect::ShellDialect, env_split, is_assignment, prefix, rules, Analyzer, Danger, Stdin, Word,
    MAX_DEPTH,
};

impl Analyzer {
    /// GNU `env`: assignments and known options, then the command. `-S`
    /// splits a string into argv and appends the remaining arguments. An
    /// option this does not know might take a value, so it asks.
    pub(super) fn env(&mut self, args: &[Word], stdin: Stdin<'_>, depth: usize) -> Option<Danger> {
        let mut index = 0;
        while let Some(word) = args.get(index) {
            let text = word.text.as_str();
            if is_assignment(text) {
                self.incomplete();
            }
            if text.starts_with('-') && !prefix::env_option_known(text) {
                self.incomplete();
            }
            index += 1;
            if text == "--" {
                break;
            }
            if is_assignment(text) || matches!(text, "-" | "-i" | "-0" | "-v") {
                continue;
            }
            let long = text.strip_prefix("--");
            let (name, value) = match long.map(|long| long.split_once('=')) {
                Some(Some((name, value))) => (Some(name), Some(value)),
                Some(None) => (long, None),
                None => (None, None),
            };
            if let Some(name) = name {
                match name {
                    "ignore-environment" | "null" | "debug" | "list-signal-handling"
                        if value.is_none() => {}
                    // Signal lists are optional and given only with `=`.
                    "block-signal" | "default-signal" | "ignore-signal" => {}
                    "split-string" => {
                        let (split, trailing) = match value {
                            Some(value) => (value, &args[index..]),
                            None => {
                                let Some((value, trailing)) = args[index..].split_first() else {
                                    return self.opaque();
                                };
                                (value.text.as_str(), trailing)
                            }
                        };
                        return self.env_split(split, trailing, stdin, depth);
                    }
                    "unset" | "chdir" => {
                        let value = match value {
                            Some(value) => Some(value),
                            None => {
                                index += 1;
                                args.get(index - 1).map(|w| w.text.as_str())
                            }
                        };
                        let Some(value) = value else {
                            return Some(Danger::Opaque);
                        };
                        if name == "chdir" {
                            self.incomplete();
                            self.outside_cwd |= self.outside(value);
                        }
                    }
                    _ => return Some(Danger::Opaque),
                }
                continue;
            }
            let Some(letters) = text.strip_prefix('-') else {
                index -= 1;
                break;
            };
            for (at, letter) in letters.char_indices() {
                let rest = &letters[at + letter.len_utf8()..];
                match letter {
                    'i' | '0' | 'v' => continue,
                    'S' | 'u' | 'C' => {
                        let value = if rest.is_empty() {
                            index += 1;
                            match args.get(index - 1) {
                                Some(word) => word.text.as_str(),
                                None => return Some(Danger::Opaque),
                            }
                        } else {
                            rest
                        };
                        if letter == 'S' {
                            return self.env_split(value, &args[index..], stdin, depth);
                        }
                        if letter == 'C' {
                            self.incomplete();
                            self.outside_cwd |= self.outside(value);
                        }
                    }
                    _ => return Some(Danger::Opaque),
                }
                break;
            }
        }
        self.words(&args[index.min(args.len())..], stdin, depth + 1)
    }

    fn env_split(
        &mut self,
        split: &str,
        trailing: &[Word],
        stdin: Stdin<'_>,
        depth: usize,
    ) -> Option<Danger> {
        if depth >= MAX_DEPTH {
            return self.opaque();
        }
        let Some(mut expanded) = env_split::words(split) else {
            return self.opaque();
        };
        expanded.extend_from_slice(trailing);
        // GNU env processes options in the expanded vector again. Source
        // argv retains its word boundaries, including quoted trailing args.
        self.env(&expanded, stdin, depth + 1)
    }

    /// The one reading of a command run with input it has not seen:
    /// `xargs` appends or substitutes its input, and `parallel`, `fd -x` and
    /// `find -exec ... {}` substitute names. That input can become any word
    /// -- an option, a subcommand, the program (`echo reset | xargs -I s git s
    /// --hard` runs `git reset --hard`) -- so the argv is never fully known
    /// and the command always asks. A `template` whose own words are already
    /// dangerous gives that reason instead; `None` means even the template
    /// could not be told from the options.
    ///
    /// Looking for removals, the input counts as one unless it can only fill
    /// arguments (`fixed`) of a program that just reads what it is given.
    pub(super) fn fed(
        &mut self,
        template: Option<&[Word]>,
        fixed: bool,
        depth: usize,
    ) -> Option<Danger> {
        self.incomplete();
        let reads = template
            .and_then(<[Word]>::first)
            .is_some_and(|program| !program.dynamic && rules::only_reads(&program.text));
        if self.removal.is_some() && fixed && reads {
            return None;
        }
        self.note_removal(true);
        // The input arrives as words, not on the standard input.
        let stdin = Stdin {
            nested: false,
            ..Stdin::GENERATED
        };
        template
            .and_then(|template| self.words(template, stdin, depth + 1))
            .filter(|danger| *danger != Danger::Opaque)
            .or(Some(Danger::Fed))
    }

    pub(super) fn find(&mut self, args: &[Word], depth: usize) -> Option<Danger> {
        let mut index = 0;
        let mut found = None;
        while let Some(word) = args.get(index) {
            index += 1;
            match word.text.as_str() {
                "-delete" => {
                    if self.first_danger_decides() {
                        return Some(Danger::Delete);
                    }
                    found = Some(Danger::Delete);
                }
                "-exec" | "-execdir" | "-ok" | "-okdir" => {
                    // `find` replaces `{}` with runtime input as well.
                    self.incomplete();
                    let end = args[index..]
                        .iter()
                        .position(|word| word.text == ";" || word.text == "+")
                        .map_or(args.len(), |at| index + at);
                    // Like `xargs`, `-exec` runs once per file found.
                    let template = &args[index..end];
                    let danger = if template.iter().any(|word| word.text.contains("{}")) {
                        self.fed(Some(template), true, depth)
                    } else {
                        self.words(template, Stdin::GENERATED, depth + 1)
                    };
                    if let Some(danger) = danger {
                        if self.first_danger_decides() {
                            return Some(danger);
                        }
                        found = found.or(Some(danger));
                    }
                    index = end;
                }
                _ => {}
            }
        }
        found
    }

    /// POSIX shells, fish and csh: `-c SCRIPT` is read; stdin or a generated
    /// file is a piped script. Options are checked against the shell's own:
    /// an unknown one might take a value (`bash +o posix -c ...`, `bash
    /// --rcfile x -c ...`), which would then be read as the script.
    pub(super) fn shell(
        &mut self,
        name: &str,
        args: &[Word],
        stdin: Stdin<'_>,
        depth: usize,
    ) -> Option<Danger> {
        let dialect = ShellDialect::from_name(name);
        let (flags, valued, long_flags, long_valued) = shell_options(name);
        let (mut index, mut inline, mut reads) = (0, false, false);
        while let Some(word) = args.get(index) {
            let text = word.text.as_str();
            index += 1;
            if text == "--" {
                break;
            }
            if text == "-" {
                reads = true;
                break;
            }
            if let Some(long) = text.strip_prefix("--") {
                // A known option can still supply startup code or an output
                // file. Reading its command does not grant that consequence.
                let option = long.split_once('=').map_or(long, |(name, _)| name);
                if long_valued.contains(&option) {
                    self.incomplete();
                    if generates_startup(word, args.get(index), stdin) {
                        return Some(Danger::PipedScript);
                    }
                }
                match long.split_once('=') {
                    Some(("command", _)) if word.dynamic => return Some(Danger::PipedScript),
                    Some(("command", script)) => return self.nested_text(dialect, script, depth),
                    Some((name, _)) if long_valued.contains(&name) => {}
                    None if long == "command" => inline = true,
                    None if long_valued.contains(&long) => index += 1,
                    None if long_flags.contains(&long) => {}
                    _ => return Some(Danger::Opaque),
                }
                continue;
            }
            let Some(letters) = text.strip_prefix('-').or_else(|| text.strip_prefix('+')) else {
                index -= 1;
                break;
            };
            for (at, letter) in letters.char_indices() {
                match letter {
                    'c' => inline = true,
                    's' => reads = true,
                    letter if flags.contains(letter) => {}
                    letter if valued.contains(letter) => {
                        // fish's short forms also accept output files.
                        if name == "fish" {
                            self.incomplete();
                        }
                        if letters[at + letter.len_utf8()..].is_empty() {
                            index += 1;
                        }
                        break;
                    }
                    _ => return Some(Danger::Opaque),
                }
            }
        }
        match args.get(index) {
            Some(script) if script.dynamic => Some(Danger::PipedScript),
            Some(script) if inline => self.nested_text(dialect, &script.text, depth),
            Some(script) if !reads && !rules::names_stdin(&script.text) => None,
            _ => stdin.generated.then_some(Danger::PipedScript),
        }
    }

    pub(super) fn powershell(
        &mut self,
        args: &[Word],
        stdin: Stdin<'_>,
        depth: usize,
    ) -> Option<Danger> {
        let mut index = 0;
        while let Some(word) = args.get(index) {
            let lower = word.text.to_ascii_lowercase();
            let Some(parameter) = lower.strip_prefix('-').or_else(|| lower.strip_prefix('/'))
            else {
                // Windows PowerShell treats a bare argument as a command.
                return self.script(&args[index..], ShellDialect::PowerShell, depth);
            };
            let (key, inline) = match parameter.split_once(':') {
                Some((key, value)) => (key, Some(value)),
                None => (parameter, None),
            };
            if key == "e" || key == "ec" || (key.len() >= 2 && "encodedcommand".starts_with(key)) {
                return Some(Danger::Opaque);
            }
            if !key.is_empty() && "command".starts_with(key) {
                return self.powershell_command(word, inline, &args[index + 1..], stdin, depth);
            }
            if !key.is_empty() && "file".starts_with(key) {
                let file = args.get(index + 1);
                return (file.is_some_and(|word| word.dynamic)
                    || (stdin.generated && file.is_none_or(|word| word.text == "-")))
                .then_some(Danger::PipedScript);
            }
            // `-` alone reads the script from stdin.
            if key.is_empty() {
                index += 1;
                continue;
            }
            let Some(takes_value) = self.powershell_option(key, word, args.get(index + 1)) else {
                return Some(Danger::Opaque);
            };
            index += if takes_value && inline.is_none() {
                2
            } else {
                1
            };
        }
        stdin.generated.then_some(Danger::PipedScript)
    }

    fn powershell_command(
        &mut self,
        word: &Word,
        inline: Option<&str>,
        rest: &[Word],
        stdin: Stdin<'_>,
        depth: usize,
    ) -> Option<Danger> {
        // `-Command:x y` runs `x y`: the inline value and every later word.
        let original = inline
            .and(word.text.split_once(':'))
            .map(|(_, value)| value);
        let mut script: Vec<Word> = original
            .map(|value| Word {
                text: value.to_owned(),
                dynamic: word.dynamic,
                end: word.end,
            })
            .into_iter()
            .collect();
        script.extend_from_slice(rest);
        if script.len() == 1 && script[0].text == "-" {
            return stdin.generated.then_some(Danger::PipedScript);
        }
        self.script(&script, ShellDialect::PowerShell, depth)
    }

    fn powershell_option(&mut self, key: &str, word: &Word, next: Option<&Word>) -> Option<bool> {
        let takes_value = POWERSHELL_VALUED
            .iter()
            .any(|name| *name == key || (key.len() >= 2 && name.starts_with(key)));
        if !prefix::powershell_option_known(key, POWERSHELL_VALUED) {
            self.incomplete();
        }
        if !takes_value
            && !POWERSHELL_FLAGS
                .iter()
                .any(|name| *name == key || (key.len() >= 3 && name.starts_with(key)))
        {
            return None;
        }
        if key == "wd" || (key.len() >= 2 && "workingdirectory".starts_with(key)) {
            let original = word.text.split_once(':').map(|(_, value)| value);
            let directory = original.or_else(|| next.map(|next| next.text.as_str()));
            if directory.is_none_or(|directory| self.outside(directory)) {
                self.outside_cwd = true;
            }
        }
        Some(takes_value)
    }
}

type ShellOptions = (
    &'static str,
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);

/// The options of the shell `name`: letters that stand alone, letters that
/// take a value, and the same two kinds of long ones. fish's
/// `-C`/`--init-command` runs a command too: not modelled, so it is not
/// listed and asks.
fn shell_options(name: &str) -> ShellOptions {
    match name {
        "fish" => (
            "ilnPNvh",
            "dofp",
            &[
                "login",
                "interactive",
                "no-execute",
                "private",
                "no-config",
                "version",
                "help",
            ],
            &[
                "debug",
                "debug-output",
                "features",
                "profile",
                "profile-startup",
            ],
        ),
        "csh" | "tcsh" => ("bdefimnqtvxVX", "", &[], &[]),
        _ => (
            "abefhiklmnprtuvxBCDEHPT",
            "oO",
            &[
                "login",
                "noprofile",
                "norc",
                "posix",
                "restricted",
                "verbose",
                "version",
                "help",
                "noediting",
                "debugger",
                "dump-strings",
                "dump-po-strings",
                "pretty-print",
            ],
            &["rcfile", "init-file"],
        ),
    }
}

/// Whether a shell's `option`, as `--rcfile`, names a script that is produced
/// at run time. Its value is attached, or the word `next`.
fn generates_startup(option: &Word, next: Option<&Word>, stdin: Stdin<'_>) -> bool {
    let value = match option.text.split_once('=') {
        Some((_, value)) => Some((value, option.dynamic)),
        None => next.map(|word| (word.text.as_str(), word.dynamic)),
    };
    value.is_some_and(|(value, dynamic)| dynamic || (stdin.generated && rules::names_stdin(value)))
}

// A parameter may be abbreviated. Any prefix of a value-taking
// name takes a value, so a value is never read as the command;
// a parameter that names nothing known asks.
const POWERSHELL_VALUED: &[&str] = &[
    "executionpolicy",
    "ep",
    "ex",
    "workingdirectory",
    "wd",
    "windowstyle",
    "w",
    "version",
    "v",
    "outputformat",
    "of",
    "inputformat",
    "if",
    "configurationname",
    "configurationfile",
    "settingsfile",
    "psconsolefile",
    "custompipename",
];

const POWERSHELL_FLAGS: &[&str] = &[
    "noprofile",
    "nop",
    "noninteractive",
    "nologo",
    "noexit",
    "sta",
    "mta",
    "login",
    "l",
    "interactive",
    "noprofileloadtime",
    "help",
    "?",
];
