//! Programs that run code of their own language, and what each command does
//! with the text on its standard input.
use super::{
    dialect::program_name,
    lexer::{Command, Output, Word},
    rules, Stdin,
};

fn is_interpreter(name: &str) -> bool {
    matches!(
        name,
        "python" | "python2" | "python3" | "py" | "perl" | "ruby" | "node" | "php" | "lua"
    )
}

/// Whether the text on `name`'s standard input is never run as shell
/// commands. What any other program does with it is not known, so there a
/// here-document is read as commands. An interpreter's own code is not read,
/// wherever it stands.
pub(super) fn takes_data(name: &str) -> bool {
    rules::only_reads(name)
        || is_interpreter(name)
        || matches!(
            name,
            "tee"
                | "sort"
                | "uniq"
                | "tr"
                | "cut"
                | "sed"
                | "awk"
                | "gawk"
                | "mawk"
                | "diff"
                | "cmp"
                | "comm"
                | "join"
                | "paste"
                | "column"
                | "nl"
                | "tac"
                | "rev"
                | "fold"
                | "fmt"
                | "base64"
                | "xxd"
                | "od"
                | "hexdump"
                | "jq"
                | "yq"
                | "bc"
                | "git"
                | "gh"
                | "patch"
                | "curl"
                | "read"
                | "true"
                | ":"
        )
}

/// For each command, whether a program that might run its input can read what
/// the command writes. `ssh host`, `at now` and a group are such programs.
pub(super) fn sent_on(commands: &[Command]) -> Vec<bool> {
    let mut sent = vec![false; commands.len()];
    if commands.iter().all(|command| command.heredocs.is_empty()) {
        return sent;
    }
    let keeps = |command: &Command| {
        let program = command.words.first().filter(|word| !word.dynamic);
        command.piped && program.is_some_and(|word| takes_data(&program_name(&word.text)))
    };
    for at in (0..commands.len()).rev() {
        sent[at] = match commands[at].output {
            Output::Shown => false,
            Output::Unknown => true,
            Output::Piped(next) => {
                !commands.get(next).is_some_and(keeps) || sent.get(next) != Some(&false)
            }
        };
    }
    sent
}

/// Whether the interpreter `name` takes its code from its standard input, so
/// a here-document there is that code and not text it could pass on.
pub(super) fn reads_own_code(name: &str, args: &[Word]) -> bool {
    let mut options = args.iter().take_while(|word| !is_stdin(word));
    is_interpreter(name)
        && options.all(|word| {
            let flags = word.text.strip_prefix('-');
            flags.is_some_and(|flags| is_python(name) && python_cluster(flags).is_none())
        })
}

fn is_python(name: &str) -> bool {
    matches!(name, "python" | "python2" | "python3" | "py")
}

fn is_stdin(word: &Word) -> bool {
    word.text == "-" || rules::names_stdin(&word.text)
}

/// The first of Python's short options in `flags` that is more than a switch,
/// and the text attached to it.
fn python_cluster(flags: &str) -> Option<(char, &str)> {
    flags
        .char_indices()
        .find(|(_, letter)| !"bBdEIOPqsSuvx".contains(*letter))
        .map(|(at, letter)| (letter, &flags[at + letter.len_utf8()..]))
}

/// Whether an interpreter runs code produced at run time: a substitution in
/// an option, in inline code or as the script's name, or a script read from
/// input nobody has seen. Arguments after a fixed script are only data to it,
/// and their substitutions are read as commands of their own.
pub(super) fn runs_generated(name: &str, args: &[Word], stdin: Stdin<'_>) -> bool {
    let input = stdin.generated || stdin.heredocs.iter().any(|heredoc| heredoc.dynamic);
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word.dynamic {
            return true;
        }
        if is_stdin(word) {
            return input;
        }
        let Some(flags) = word.text.strip_prefix('-') else {
            return false;
        };
        let option = python_cluster(flags).filter(|_| is_python(name));
        match option {
            None if is_python(name) => {}
            // Everything after the code or module is an argument to it.
            Some(('c', "")) => return words.next().is_some_and(|code| code.dynamic),
            Some(('c', _)) => return false,
            Some(('m', attached)) => {
                let module = words.next().filter(|_| attached.is_empty());
                let named = module.map_or(attached, |word| word.text.as_str());
                return module.is_some_and(|word| word.dynamic)
                    || (input && matches!(named, "code" | "asyncio" | "pdb" | "IPython"));
            }
            Some(('W' | 'X', attached)) => {
                if attached.is_empty() && words.next().is_some_and(|value| value.dynamic) {
                    return true;
                }
            }
            // `-i` reads more code after the script. Another option may take
            // the next word, or set more code.
            _ => return args.iter().any(|word| word.dynamic) || (input && !has_code(name, args)),
        }
    }
    input
}

/// Whether an option gives `name` its whole code, so its input is only data.
fn has_code(name: &str, args: &[Word]) -> bool {
    let given = |options: &[&str]| args.iter().any(|w| options.contains(&w.text.as_str()));
    // The code must follow: an option before it could have taken `-e` itself.
    let follows = |at: usize| args.get(at + 1).is_some_and(|w| !w.text.starts_with('-'));
    let clustered = args.iter().enumerate().any(|(at, word)| {
        let switches = word
            .text
            .strip_prefix('-')
            .and_then(|flags| flags.strip_suffix(['e', 'E']));
        follows(at)
            && switches.is_some_and(|flags| {
                flags
                    .chars()
                    .all(|c| c.is_ascii_digit() || "acnplswtTuUWX".contains(c))
            })
    });
    let code = match name {
        "perl" | "ruby" => clustered,
        "node" => {
            !given(&["-i", "--interactive"]) && given(&["-e", "--eval", "-p", "--print", "-pe"])
        }
        "php" => !given(&["-a"]) && given(&["-r"]),
        "lua" => !given(&["-i"]) && given(&["-e"]),
        _ => false,
    };
    code && !args.iter().any(is_stdin)
}
