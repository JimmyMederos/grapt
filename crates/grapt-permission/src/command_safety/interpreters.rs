//! Programs that run code of their own language, and what each command does
//! with the text on its standard input.
use super::{
    dialect::program_name,
    is_assignment,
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
        program.is_some_and(|word| takes_data(&program_name(&word.text)))
    };
    for at in (0..commands.len()).rev() {
        sent[at] = match commands[at].output {
            Output::Shown => false,
            Output::Unknown | Output::Word => true,
            Output::Argument(host) => {
                !commands.get(host).is_some_and(keeps_argument) || sent.get(host) != Some(&false)
            }
            Output::Piped(next, pipe) => {
                let reader = commands.get(next).filter(|command| command.pipe == pipe);
                !reader.is_some_and(keeps) || sent.get(next) != Some(&false)
            }
        };
    }
    sent
}

/// Whether the text in a command's words, or in the input it is redirected
/// to read, stays data. A variable is not followed to where it is used.
fn keeps_argument(command: &Command) -> bool {
    const MAX_WRAPPERS: usize = 8;
    let mut words = command.words.as_slice();
    for _ in 0..MAX_WRAPPERS {
        let start = words.iter().take_while(|word| is_assignment(&word.text));
        words = &words[start.count()..];
        let Some((first, args)) = words.split_first() else {
            return !command.words.is_empty();
        };
        let name = program_name(&first.text);
        words = match rules::wrapped(&name, args) {
            Some(Some(rest)) => rest,
            Some(None) => return false,
            // An option of `env` could take the next word.
            None if name == "env" && args.first().is_some_and(|w| !w.text.starts_with('-')) => args,
            None => {
                let stores = matches!(
                    name.as_str(),
                    "printf"
                        | "export"
                        | "local"
                        | "declare"
                        | "typeset"
                        | "readonly"
                        | "test"
                        | "["
                        | "[["
                );
                return !first.dynamic && (stores || takes_data(&name));
            }
        };
    }
    false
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
        // An empty name is no script: node and perl then read their input.
        if is_stdin(word) || word.text.is_empty() {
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
                let module = if attached.is_empty() {
                    words.next()
                } else {
                    None
                };
                let named = module.map_or(attached, |word| word.text.as_str());
                return module.is_some_and(|word| word.dynamic)
                    || module_runs(named, words.as_slice(), input);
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

/// Whether Python's `module` runs code produced at run time, given `args`.
fn module_runs(module: &str, args: &[Word], input: bool) -> bool {
    let reads_code = |name: &str| {
        matches!(
            name,
            "code" | "asyncio" | "pdb" | "IPython" | "ptpython" | "bpython"
        )
    };
    let runs_args = reads_code(module)
        || matches!(
            module,
            "cProfile" | "profile" | "trace" | "runpy" | "doctest" | "timeit"
        );
    // Such a module can be told to run another one.
    let reads = |word: &Word| {
        let name = word.text.strip_prefix("-m").unwrap_or(&word.text);
        is_stdin(word) || (runs_args && reads_code(name))
    };
    (runs_args && args.iter().any(|word| word.dynamic))
        || (input && (reads_code(module) || args.iter().any(reads)))
}

/// One option of an interpreter other than Python.
enum Opt {
    /// It neither takes a word nor reads code from the input.
    Switch,
    /// It takes the next word, whatever that looks like.
    Valued,
    /// The next word is code.
    Code,
    /// Code is attached to it.
    Inline,
    Unknown,
}

/// Whether an interpreter is given its whole code in its arguments, so its
/// input is only data. Every option up to its script must be a known one: any
/// other could take `-e` as its value, or read more code from the input.
fn has_code(name: &str, args: &[Word]) -> bool {
    if args.iter().any(is_stdin) {
        return false;
    }
    let given = |word: Option<&Word>| word.is_some_and(|word| !word.text.is_empty());
    let mut code = false;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if !word.text.starts_with('-') {
            return code || given(Some(word));
        }
        if word.text == "--" {
            return code || given(words.next());
        }
        match option(name, &word.text) {
            Opt::Switch => {}
            Opt::Valued if words.next().is_some() => {}
            Opt::Code if given(words.next().filter(|w| !w.text.starts_with('-'))) => code = true,
            Opt::Inline => code = true,
            _ => return false,
        }
    }
    code
}

fn option(name: &str, text: &str) -> Opt {
    let known = |options: &[&str]| options.contains(&text);
    match name {
        "perl" | "ruby" => clustered(name == "perl", text),
        // `--print=CODE` is no code to node: it prints what its input holds.
        "node" if known(&["-e", "--eval", "-p", "--print", "-pe"]) => Opt::Code,
        "node" if known(&["-r", "--require", "--import"]) => Opt::Valued,
        "node" if text.starts_with("--eval=") && text != "--eval=" => Opt::Inline,
        "node"
            if known(&[
                "--no-warnings",
                "--no-deprecation",
                "--trace-warnings",
                "--enable-source-maps",
                "--experimental-strip-types",
                "--input-type=module",
                "--input-type=commonjs",
            ]) || text.starts_with("--max-old-space-size=") =>
        {
            Opt::Switch
        }
        "php" if text == "-r" => Opt::Code,
        "php" if known(&["-n", "-q"]) => Opt::Switch,
        "lua" if text == "-e" => Opt::Code,
        "lua" if text == "-l" => Opt::Valued,
        _ => Opt::Unknown,
    }
}

/// A cluster of perl's or ruby's one-letter options.
fn clustered(perl: bool, text: &str) -> Opt {
    let flags = text.strip_prefix('-').unwrap_or_default();
    for (at, letter) in flags.char_indices() {
        let attached = &flags[at + letter.len_utf8()..];
        return match letter {
            'e' if attached.is_empty() => Opt::Code,
            'e' => Opt::Inline,
            'E' if perl && attached.is_empty() => Opt::Code,
            'E' if perl => Opt::Inline,
            // The rest of the word is a suffix for the file's old text.
            'i' => Opt::Switch,
            'M' | 'm' if perl && !attached.is_empty() => Opt::Switch,
            'F' if !attached.is_empty() => Opt::Switch,
            'I' if attached.is_empty() => Opt::Valued,
            'I' => Opt::Switch,
            'r' if !perl && attached.is_empty() => Opt::Valued,
            'r' if !perl && !rules::names_stdin(attached) => Opt::Switch,
            'a' | 'n' | 'p' | 'l' | 's' | 'w' | 'W' | '0'..='9' => continue,
            't' | 'T' | 'u' | 'U' | 'X' if perl => continue,
            _ => Opt::Unknown,
        };
    }
    Opt::Switch
}
