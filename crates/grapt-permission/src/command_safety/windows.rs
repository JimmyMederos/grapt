//! Windows shell switches whose command text needs another lexer pass.
use super::{
    dialect::{program_name, ShellDialect as Dialect},
    join,
    lexer::Command,
    Analyzer, Danger, Stdin, Word,
};

impl Analyzer {
    /// These forms re-expand input or choose a command boundary not modelled
    /// here. Keep visible restrictions, but never let a partial reading, or a
    /// milder danger inside it, answer for the whole expression.
    pub(super) fn launch(&mut self, args: &[Word], depth: usize) -> Option<Danger> {
        self.incomplete();
        self.note_removal(true);
        if args.iter().any(|word| is(word, &["runas"])) {
            return Some(Danger::Privilege);
        }
        self.script(args, Dialect::Cmd, depth)
            .or(Some(Danger::Opaque))
    }

    /// Looking for removals, every `if` is judged by what it runs.
    pub(super) fn reads_if(&self, name: &str) -> bool {
        name == "if" && self.removal.is_some()
    }

    /// A cmd `if` or `for` always asks. Looking for removals, only the commands
    /// it runs count: an `if` branch on the same line is read here, and
    /// a parenthesized one, or a `for` body, is a command of its own.
    pub(super) fn control(
        &mut self,
        name: &str,
        args: &[Word],
        stdin: Stdin<'_>,
        depth: usize,
    ) -> Option<Danger> {
        if self.removal.is_none() || (name == "for" && runs_set(args)) {
            return self.opaque();
        }
        let first = args.first().filter(|_| name == "if")?;
        if self.dialect != Dialect::Cmd && args.iter().any(ends_condition) {
            if let Some(danger) = self.started_shell(args, stdin, depth) {
                return Some(danger);
            }
        }
        let body = if self.dialect == Dialect::Cmd {
            let Some(body) = if_body(args) else {
                return self.opaque();
            };
            body
        } else if first.text.len() > 1
            && first.text.starts_with(['%', '!'])
            && !first.dynamic
            && !first.text.contains('$')
        {
            // Only cmd expands this word; for another shell it names nothing.
            return None;
        } else {
            args
        };
        self.words(body, stdin, depth + 1)
    }

    /// Another shell reads a cmd `if` without knowing where its condition
    /// ends. That reading is there for the shells the line starts, so each is
    /// read from its name on.
    fn started_shell(&mut self, args: &[Word], stdin: Stdin<'_>, depth: usize) -> Option<Danger> {
        let shells = args.iter().enumerate().filter_map(|(at, word)| {
            // cmd ends a condition at these as well.
            let program = word.text.rsplit([',', ';', '=']).next()?;
            let program = program.trim_start_matches('@');
            is_shell(&program_name(program)).then_some((at, program))
        });
        for (count, (at, program)) in shells.enumerate() {
            if count == MAX_STARTED_SHELLS {
                return self.opaque();
            }
            let mut command = vec![Word {
                text: program.to_owned(),
                dynamic: args[at].dynamic,
            }];
            command.extend_from_slice(&args[at + 1..]);
            if let Some(danger) = self.words(&command, stdin, depth + 1) {
                return Some(danger);
            }
        }
        None
    }

    /// Read `words` as the command text `dialect`'s shell is started with.
    pub(super) fn script(
        &mut self,
        words: &[Word],
        dialect: Dialect,
        depth: usize,
    ) -> Option<Danger> {
        if words.iter().any(|word| word.dynamic) {
            return Some(Danger::PipedScript);
        }
        self.nested_text(Some(dialect), &join(words), depth)
    }

    pub(super) fn cmd(&mut self, args: &[Word], stdin: Stdin<'_>, depth: usize) -> Option<Danger> {
        for (index, word) in args.iter().enumerate() {
            let mut rest = word.text.as_str();
            if !rest.starts_with('/') {
                return self.script(&args[index..], Dialect::Cmd, depth);
            }
            while let Some(switch) = rest.strip_prefix('/') {
                let Some(letter) = switch.chars().next() else {
                    return self.opaque();
                };
                let tail = &switch[letter.len_utf8()..];
                if matches!(letter.to_ascii_lowercase(), 'c' | 'k' | 'r') {
                    // /cCOMMAND and /d/cCOMMAND are accepted without spaces.
                    let mut script = Vec::new();
                    if !tail.is_empty() {
                        script.push(Word {
                            text: tail.to_owned(),
                            dynamic: word.dynamic,
                        });
                    }
                    script.extend_from_slice(&args[index + 1..]);
                    return self.script(&script, Dialect::Cmd, depth);
                }
                let end = switch.find('/').unwrap_or(switch.len());
                let option = switch[..end].to_ascii_lowercase();
                if !matches!(
                    option.as_str(),
                    "d" | "s"
                        | "q"
                        | "a"
                        | "u"
                        | "e:on"
                        | "e:off"
                        | "f:on"
                        | "f:off"
                        | "v:on"
                        | "v:off"
                ) {
                    return self.opaque();
                }
                // Enabled expansion and startup processing are not literal argv.
                if matches!(option.as_str(), "v:on" | "e:on") {
                    self.incomplete();
                }
                rest = &switch[end..];
            }
        }
        stdin.generated.then_some(Danger::PipedScript)
    }
}

fn is(word: &Word, names: &[&str]) -> bool {
    names
        .iter()
        .any(|name| word.text.eq_ignore_ascii_case(name))
}

/// Whether `word` could belong to a cmd condition, which `,`, `;` and `=`
/// split further than another shell does.
fn ends_condition(word: &Word) -> bool {
    let parts = word.text.split([',', ';', '=']);
    is_condition(&word.text) || parts.into_iter().any(is_condition)
}

/// `text` with a `\` before a shell's name turned into `/`: cmd reads both as
/// the end of a directory, and a POSIX shell drops the first.
pub(super) fn shell_paths(text: &str) -> String {
    const LONGEST_NAME: usize = 16;
    let mut out = String::with_capacity(text.len());
    let mut parts = text.split('\\');
    out.push_str(parts.next().unwrap_or_default());
    for part in parts {
        let end = part
            .char_indices()
            .take(LONGEST_NAME)
            .find(|(_, c)| !c.is_ascii_alphanumeric() && *c != '.')
            .map_or(part.len().min(LONGEST_NAME), |(at, _)| at);
        let shell = part
            .get(..end)
            .is_some_and(|name| is_shell(&program_name(name)));
        out.push(if shell { '/' } else { '\\' });
        out.push_str(part);
    }
    out
}

/// How many shells one cmd `if` is searched for.
const MAX_STARTED_SHELLS: usize = 8;

fn is_shell(name: &str) -> bool {
    Dialect::from_name(name).is_some() || matches!(name, "fish" | "csh" | "tcsh")
}

/// Whether cmd drops a `^` from `text`: it keeps one in double quotes.
pub(super) fn escapes(text: &str) -> bool {
    text.split('"').step_by(2).any(|plain| plain.contains('^'))
}

const IF_TESTS: &[&str] = &["exist", "errorlevel", "defined", "cmdextversion"];
const IF_OPERATORS: &[&str] = &["equ", "neq", "lss", "leq", "gtr", "geq"];

/// What an `if` split as cmd splits it can run on its own line. `None` when
/// a variable or a glued word leaves open where the condition ends.
fn if_body(args: &[Word]) -> Option<&[Word]> {
    let glued = |word: &Word, names: &[&str]| {
        let text = word.text.to_ascii_lowercase();
        names
            .iter()
            .any(|name| text.len() > name.len() && text.starts_with(name))
    };
    let compares = |word: &Word| {
        is(word, IF_OPERATORS) || (!word.text.is_empty() && word.text.trim_matches('=').is_empty())
    };
    // `not==not` compares two words, so there `not` is no prefix.
    let prefix =
        |at: &usize| is(&args[*at], &["/i", "not"]) && !args.get(at + 1).is_some_and(compares);
    // cmd splits `%A:b=c,d%` before it expands it, so such an operand ends in a
    // later word. An unset `%A%` also leaves its last `%` to open `%B:c=d,e%`.
    let cut = |word: &Word| {
        ['%', '!'].into_iter().any(|mark| {
            let parts: Vec<_> = word.text.split(mark).collect();
            parts.len() > 1
                && (word.text.contains(':')
                    || parts.len() % 2 == 0
                    || parts.iter().skip(1).step_by(2).any(|name| name.is_empty()))
        })
    };
    let start = (0..args.len()).take_while(prefix).count();
    let condition = &args[start..];
    match condition {
        [test, operator, ..] if is(test, IF_TESTS) && compares(operator) => None,
        [test, subject, body @ ..] if is(test, IF_TESTS) => (!cut(subject)).then_some(body),
        [left, operator, right, body @ ..] if compares(operator) => {
            (!cut(left) && !cut(right)).then_some(body)
        }
        [first, ..] if glued(first, IF_TESTS) || glued(first, &["/i", "not"]) => None,
        [_, second, ..] if glued(second, IF_OPERATORS) => None,
        // cmd splits `%A:~0,1%` at its comma, so any part of one counts. A
        // `!` alone is another shell's.
        _ if condition
            .iter()
            .any(|word| word.text.contains(['%', '!']) && word.text != "!") =>
        {
            None
        }
        // cmd refuses any other condition, so this is another shell's `if`.
        _ => Some(args),
    }
}

/// Whether a cmd `for` can run its set: `/f` does, and an unread word could
/// be `/f`. cmd splits `%A:~0,1%` at its comma, so a part of one counts too.
fn runs_set(args: &[Word]) -> bool {
    args.iter().any(|word| {
        word.unread()
            || (word.text.contains(':') && word.text.contains(['%', '!']))
            || word.text.to_ascii_lowercase().starts_with("/f")
    })
}

/// Whether the command at `at` is really the parenthesized file patterns of
/// a cmd `for ... in (*.c) do`, which name no program.
pub(super) fn is_pattern_set(commands: &[Command], at: usize) -> bool {
    let first = |at: usize| commands.get(at).and_then(|command| command.words.first());
    let set = &commands[at];
    set.argument_group
        && first(at).is_some_and(|word| word.text.contains(['*', '?']))
        && first(at + 1).is_some_and(|word| is(word, &["do"]))
        && at.checked_sub(1).is_some_and(|before| {
            matches!(commands[before].words.as_slice(), [name, args @ .., last]
                if is(name, &["for"])
                    && is(last, &["in"])
                    && control_flow("for", args)
                    && !runs_set(args))
        })
}

fn is_condition(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    ["exist", "errorlevel", "defined", "cmdextversion", "not"]
        .iter()
        .any(|keyword| text.starts_with(keyword))
        || matches!(
            text.as_str(),
            "/i" | "equ" | "neq" | "lss" | "leq" | "gtr" | "geq"
        )
        || text.contains("==")
}

/// cmd conditions and loops choose a command after runtime-only input.
/// POSIX control words retain their existing lexer traversal.
pub(super) fn control_flow(name: &str, args: &[Word]) -> bool {
    match name {
        "if" => args.iter().any(|word| is_condition(&word.text)),
        "for" => args
            .first()
            .is_some_and(|word| word.text.starts_with(['/', '%', '!'])),
        _ => false,
    }
}

/// cmd accepts punctuation next to internal command names without a space.
/// The general path/argv lexer cannot certify that boundary as a literal path.
pub(super) fn attached_command(word: &str) -> bool {
    let lower = word.trim_start_matches('@').to_ascii_lowercase();
    if lower.is_empty() && word.starts_with('@') {
        return true;
    }
    [
        "cmd", "cmd.exe", "call", "start", "if", "for", "rd", "rmdir", "del", "erase", "move",
        "ren", "rename",
    ]
    .iter()
    .any(|name| {
        lower.strip_prefix(name).is_some_and(|tail| {
            !matches!(tail, ".exe" | ".cmd" | ".bat" | ".com")
                && tail.starts_with(['/', '.', ':', '=', ',', ';'])
        })
    })
}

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
