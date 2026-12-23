//! Resolve Git's global options before classifying its literal subcommand.
use super::{lexer::Word, Danger};

/// Only modeled global options and builtins have a known command boundary.
/// Config overrides can install aliases; unknown commands can be aliases or
/// external executables, so neither can support an unasked execution or grant.
fn arguments(args: &[Word]) -> Result<&[Word], Danger> {
    let command = literal_command(args)?;
    if command.overrides_config {
        return Err(Danger::Git);
    }
    let rest = command.args;
    if rest
        .first()
        .is_some_and(|word| !is_known_builtin(word.text.as_str()))
    {
        return Err(Danger::Opaque);
    }
    // These builtins themselves wrap shell commands rather than just Git
    // arguments. Their executed text cannot form a literal argv grant.
    if rest
        .first()
        .is_some_and(|command| match command.text.as_str() {
            "submodule" => rest.iter().any(|word| word.text == "foreach"),
            "bisect" | "rebase" => true,
            _ => false,
        })
    {
        return Err(Danger::Opaque);
    }
    Ok(rest)
}

fn config_override(text: &str) -> bool {
    text.starts_with("-c") || text == "--config-env" || text.starts_with("--config-env=")
}

pub(super) fn prefix_globals_safe(options: &[Word]) -> bool {
    options.iter().all(|word| {
        matches!(
            word.text.as_str(),
            "-p" | "-P" | "--paginate" | "--no-pager"
        )
    })
}

pub(super) struct LiteralCommand<'a> {
    pub(super) globals: &'a [Word],
    pub(super) args: &'a [Word],
    overrides_config: bool,
}

/// The literal boundary is useful even when the subcommand can execute
/// opaque text. Return the original global options for the grant check.
pub(super) fn literal_command(args: &[Word]) -> Result<LiteralCommand<'_>, Danger> {
    let mut index = 0;
    let mut overrides_config = false;
    while let Some(word) = args.get(index) {
        let text = word.text.as_str();
        if !text.starts_with('-') {
            break;
        }
        match text {
            "-c" | "--config-env" | "-C" | "--git-dir" | "--work-tree" | "--namespace"
            | "--super-prefix" => {
                overrides_config |= config_override(text);
                args.get(index + 1)
                    .ok_or_else(|| unmodeled_global(overrides_config))?;
                index += 2;
            }
            _ if config_override(text) => {
                overrides_config = true;
                index += 1;
            }
            "-p"
            | "-P"
            | "--paginate"
            | "--no-pager"
            | "--bare"
            | "--no-replace-objects"
            | "--no-optional-locks"
            | "--literal-pathspecs"
            | "--glob-pathspecs"
            | "--noglob-pathspecs"
            | "--icase-pathspecs"
            | "--no-lazy-fetch"
            | "--no-advice"
            | "--version"
            | "--help"
            | "-v"
            | "-h" => index += 1,
            _ if text.starts_with("-C")
                || [
                    "--git-dir=",
                    "--work-tree=",
                    "--namespace=",
                    "--super-prefix=",
                ]
                .iter()
                .any(|prefix| text.starts_with(prefix)) =>
            {
                index += 1;
            }
            _ => return Err(unmodeled_global(overrides_config)),
        }
    }
    let (globals, args) = args.split_at(index);
    Ok(LiteralCommand {
        globals,
        args,
        overrides_config,
    })
}

fn unmodeled_global(overrides_config: bool) -> Danger {
    if overrides_config {
        Danger::Git
    } else {
        Danger::Opaque
    }
}

fn is_known_builtin(name: &str) -> bool {
    matches!(
        name,
        "add"
            | "am"
            | "apply"
            | "archive"
            | "bisect"
            | "blame"
            | "branch"
            | "bundle"
            | "cat-file"
            | "check-ignore"
            | "check-ref-format"
            | "checkout"
            | "cherry"
            | "cherry-pick"
            | "clean"
            | "clone"
            | "commit"
            | "config"
            | "describe"
            | "diff"
            | "diff-files"
            | "diff-index"
            | "diff-tree"
            | "fetch"
            | "for-each-ref"
            | "format-patch"
            | "fsck"
            | "gc"
            | "grep"
            | "help"
            | "init"
            | "log"
            | "ls-files"
            | "ls-remote"
            | "ls-tree"
            | "merge"
            | "merge-base"
            | "mv"
            | "notes"
            | "pull"
            | "push"
            | "range-diff"
            | "rebase"
            | "reflog"
            | "remote"
            | "repack"
            | "reset"
            | "restore"
            | "rev-list"
            | "rev-parse"
            | "revert"
            | "rm"
            | "shortlog"
            | "show"
            | "show-ref"
            | "sparse-checkout"
            | "stash"
            | "status"
            | "submodule"
            | "switch"
            | "symbolic-ref"
            | "tag"
            | "update-index"
            | "update-ref"
            | "verify-commit"
            | "verify-tag"
            | "version"
            | "worktree"
    )
}

/// Whether a Git command [`danger`] leaves unasked still takes files away, or
/// has an unread word where an option or subcommand decides that.
pub(super) fn removes(args: &[Word]) -> bool {
    let Ok(LiteralCommand { args, .. }) = literal_command(args) else {
        return true;
    };
    let Some((subcommand, rest)) = args.split_first() else {
        return false;
    };
    let names = |names: &[&str]| rest.iter().any(|word| names.contains(&word.text.as_str()));
    // Options may stand before a nested subcommand, and hide it.
    let nested = rest
        .iter()
        .position(|word| !word.text.starts_with('-'))
        .map_or(rest, |at| &rest[..=at]);
    let unread_first = nested.iter().any(Word::unread);
    match subcommand.text.as_str() {
        "mv" => true,
        "rm" => {
            let valued = ('\0', &["pathspec-from-file"][..]);
            rest.iter().any(Word::unread) || !spared(rest, '\0', "--cached", valued)
        }
        "worktree" => unread_first || names(&["remove", "move"]),
        "submodule" => unread_first || names(&["deinit"]),
        "stash" | "reflog" => unread_first,
        "reset" | "clean" | "push" | "branch" | "checkout" | "restore" | "switch" => {
            rest.iter().any(Word::unread)
        }
        _ => false,
    }
}

/// Whether an option that spares the worktree is really given: before `--`,
/// not negated, and not the value of an option (`valued`) that takes one.
fn spared(rest: &[Word], letter: char, long: &str, valued: (char, &[&str])) -> bool {
    let mut found = false;
    let mut words = rest.iter().map(|word| word.text.as_str());
    while let Some(text) = words.next() {
        if text == "--" {
            break;
        }
        if text.starts_with("--no-") {
            return false;
        }
        if let Some(name) = text.strip_prefix("--") {
            found |= text == long;
            if valued.1.iter().any(|valued| valued.starts_with(name)) {
                words.next();
            }
        } else if let Some(cluster) = text.strip_prefix('-') {
            let (flags, value) = cluster.split_once(valued.0).unwrap_or((cluster, "-"));
            found |= flags.contains(letter);
            if value.is_empty() {
                words.next();
            }
        }
    }
    found
}

/// Git accepts any unambiguous prefix of a long option, with or without `=value`.
fn given(text: &str, option: &str) -> bool {
    let text = text.split_once('=').map_or(text, |(name, _)| name);
    text == option || (text.len() > 2 && text.starts_with("--") && option.starts_with(text))
}

pub(super) fn danger(args: &[Word]) -> Option<Danger> {
    let args = match arguments(args) {
        Ok(args) => args,
        Err(danger) => return Some(danger),
    };
    let subcommand = args.first()?;
    let rest = &args[1..];
    // Everything after `--` is a path, however it is spelled.
    let options = rest
        .split(|word| word.text == "--")
        .next()
        .unwrap_or_default();
    let has = |names: &[&str]| {
        options
            .iter()
            .any(|word| names.iter().any(|name| given(&word.text, name)))
    };
    let short = |letter: char| {
        options.iter().any(|word| {
            word.text
                .strip_prefix('-')
                .is_some_and(|flags| !flags.starts_with('-') && flags.contains(letter))
        })
    };
    let positionals = || rest.iter().filter(|word| !word.text.starts_with('-'));
    let destructive = match subcommand.text.as_str() {
        "reset" => has(&["--hard"]),
        "clean" => !spared(rest, 'n', "--dry-run", ('e', &["exclude"])),
        "push" => {
            has(&[
                "--force",
                "--delete",
                "--mirror",
                "--prune",
                "--force-if-includes",
                "--force-with-lease",
            ]) || short('f')
                || short('d')
                || positionals().any(|word| {
                    word.text.starts_with('+')
                        || (word.text.starts_with(':') && word.text.len() > 1)
                })
        }
        "branch" => {
            short('D')
                || short('M')
                || short('C')
                || ((has(&["--delete"]) || short('d')) && (has(&["--force"]) || short('f')))
        }
        // `git checkout NAME` restores the file NAME when one exists, and
        // nothing here can tell a file from a branch: only branch creation
        // with at most a start point stays unasked (`git switch` never discards).
        "checkout" => {
            let creates = has(&["-b", "-B", "--orphan"]);
            let paths = positionals().count() - usize::from(creates && positionals().count() > 0);
            let allowed = if creates { 1 } else { 0 };
            options.len() < rest.len()
                || has(&["--force", "--ours", "--theirs", "--patch"])
                || short('f')
                || short('p')
                || positionals().any(|word| {
                    word.text == "."
                        || word.text.starts_with("./")
                        || word.text.starts_with(":/")
                        || word.text.contains('*')
                })
                || paths > allowed
        }
        "restore" => {
            let valued = &["source", "pathspec-from-file", "conflict"];
            let staged = spared(rest, 'S', "--staged", ('s', valued));
            let worktree = has(&["--worktree"]) || short('W');
            !staged || worktree
        }
        "switch" => {
            has(&["--discard-changes", "--force", "--force-create"]) || short('f') || short('C')
        }
        "stash" => rest
            .first()
            .is_some_and(|word| matches!(word.text.as_str(), "drop" | "clear")),
        "reflog" => rest
            .first()
            .is_some_and(|word| matches!(word.text.as_str(), "expire" | "delete")),
        "rm" => has(&["--force"]) || short('f'),
        // Only literal builtins reach here; aliases and external commands
        // were rejected by `arguments`.
        _ => false,
    };
    destructive.then_some(Danger::Git)
}
