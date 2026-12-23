//! Programs that run code of their own language, and what each command does
//! with the text on its standard input.
use super::{lexer::Word, rules, Stdin};

/// Whether the text on `name`'s standard input is never run as shell
/// commands. What any other program does with it is not known, so there a
/// here-document is read as commands. An interpreter's own code is not read,
/// wherever it stands.
pub(super) fn takes_data(name: &str) -> bool {
    rules::only_reads(name)
        || matches!(
            name,
            "python" | "python2" | "python3" | "py" | "perl" | "ruby" | "node" | "php" | "lua"
        )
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

/// Whether an interpreter runs code produced at run time: a substitution in
/// an option, in inline code or as the script's name, or a script read from
/// input nobody has seen. Arguments after a fixed script are only data to it,
/// and their substitutions are read as commands of their own.
pub(super) fn runs_generated(name: &str, args: &[Word], stdin: Stdin<'_>) -> bool {
    let input = stdin.generated || stdin.heredocs.iter().any(|heredoc| heredoc.dynamic);
    let python = matches!(name, "python" | "python2" | "python3" | "py");
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let text = word.text.as_str();
        if word.dynamic {
            return true;
        }
        if text == "-" || rules::names_stdin(text) {
            return input;
        }
        let Some(flags) = text.strip_prefix('-') else {
            return false;
        };
        if python && flags.chars().all(|c| "bBdEiIOPqsSuvx".contains(c)) {
            continue;
        }
        // Everything after the code or module is an argument to it.
        if python && matches!(flags, "c" | "m") {
            return words.next().is_some_and(|code| code.dynamic);
        }
        // Another option may take the next word, or set more code.
        let script = args.iter().find(|word| !word.text.starts_with('-'));
        return args.iter().any(|word| word.dynamic)
            || (input && (script.is_none() || args.iter().any(|word| word.text == "-")));
    }
    input
}
