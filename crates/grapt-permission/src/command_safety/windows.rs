//! Windows shell switches whose command text needs another lexer pass.
use super::{
    dialect::ShellDialect as Dialect, join, lexer::Command, Analyzer, Danger, Stdin, Word,
    MAX_DEPTH,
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

    /// Read what cmd hands to the shells and `cmd /c` scripts it was seen to
    /// start in `text`: the line as written, separators and foreign quotes
    /// included. Each is read from its own name on, so nothing else on the
    /// line can stand in for it.
    pub(super) fn tails(&mut self, text: &str, depth: usize) -> Option<Danger> {
        let mut found = None;
        let tails = std::mem::take(&mut self.tails);
        if tails.is_empty() {
            return None;
        }
        // Each would be copied only to be found too deep.
        if depth >= MAX_DEPTH {
            return self.opaque();
        }
        let characters = text.chars().collect::<Vec<_>>();
        for tail in tails {
            if tail.start == 0 {
                // Its words were put together from elsewhere.
                if self.removal.is_some() {
                    found = found.or(self.opaque());
                }
                continue;
            }
            let rest = characters.get(tail.start..).unwrap_or_default();
            if self.left < rest.len() {
                return found.or(self.opaque());
            }
            let rest = rest.iter().collect::<String>();
            let rest = rest.trim_start_matches([' ', '\t', ',', ';', '=']);
            // A pipe has cmd read, and so unescape, its sides twice.
            let piped = self.removal.is_some() || text.contains('|');
            if piped && (rest.contains("^^") || tail.before.contains("^^")) {
                found = found.or(self.opaque());
            }
            let script = tail.before + &unescaped(rest);
            // `cmd /c "..."` drops the first quote and the last.
            let unquoted = script.trim_start().strip_prefix('"').map(str::to_owned);
            let dialects = tail.dialect.map_or(Dialect::EVERY, Dialect::alone);
            let outer = std::mem::replace(&mut self.dialects, dialects);
            for script in std::iter::once(script).chain(unquoted) {
                found = found.or(self.same_text(&script, depth + 1));
            }
            self.dialects = outer;
        }
        found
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
                    if self.dialect == Dialect::Cmd && self.reading.is_none() {
                        self.tails.push(Tail {
                            before: format!("{tail} "),
                            start: word.end,
                            dialect: Some(Dialect::Cmd),
                        });
                    }
                    let mut script = Vec::new();
                    if !tail.is_empty() {
                        script.push(Word {
                            text: tail.to_owned(),
                            dynamic: word.dynamic,
                            end: word.end,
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

/// Text cmd hands on as written, found while its line was read.
pub(super) struct Tail {
    /// What stands before it once its program was recognized.
    before: String,
    /// Where it starts in the line, or 0 when that is not known.
    start: usize,
    /// The dialect it is read in; `None` for a shell with rules of its own.
    dialect: Option<Dialect>,
}

impl Tail {
    /// What follows the name of the shell `name`, unless it is no shell or is
    /// cmd, which reads only what follows its `/c`.
    pub(super) fn of_shell(name: &str, word: &Word) -> Option<Self> {
        (is_shell(name) && name != "cmd").then(|| Self {
            before: format!("{name} "),
            start: word.end,
            dialect: Dialect::from_name(name),
        })
    }
}

/// `text` without the `^` cmd drops: it keeps one in double quotes.
fn unescaped(text: &str) -> String {
    let mut quoted = false;
    let mut out = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(ch) = characters.next() {
        if ch == '^' && !quoted {
            out.extend(characters.next().filter(|next| *next != '\n'));
            continue;
        }
        quoted ^= ch == '"';
        out.push(ch);
    }
    out
}

fn is_shell(name: &str) -> bool {
    Dialect::from_name(name).is_some() || matches!(name, "fish" | "csh" | "tcsh")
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
