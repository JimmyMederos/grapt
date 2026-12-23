//! Compatibility detection is only a reason to ASK for an unconfined grant.
//! It never authorizes a command or retries an effect that may have executed.
use std::path::PathBuf;

#[cfg(any(windows, test))]
use super::*;
#[cfg(any(windows, test))]
use std::{collections::BTreeMap, io::Read, sync::Mutex};

#[cfg(any(windows, test))]
pub(in crate::tools) const REASON: &str = "msys runtime needs a named-object namespace";
pub(in crate::tools) const SIGN_IN_REASON: &str =
    "remote Git and SSH commands need sign-in details the sandbox hides";
pub(in crate::tools) const REQUESTED_REASON: &str =
    "msys_unconfined requested: command and all children run without OS containment";
#[cfg(any(windows, test))]
pub(in crate::tools) const SESSION_REASON: &str =
    "session MSYS grant: command and all children run without OS containment";

/// What the person deciding can do about `reason`, in one sentence.
pub(in crate::tools) fn advice(reason: &str) -> &'static str {
    match reason {
        SIGN_IN_REASON => {
            "The sandbox hides your Git and SSH sign-in details, which this command may need."
        }
        REQUESTED_REASON => {
            "The agent asked for this. Commit signing or a hook may need files the sandbox hides."
        }
        _ => "With Git for Windows 2.98 or newer, Bash and local Git commands stay contained without asking.",
    }
}

#[cfg(windows)]
pub(in crate::tools) fn failure_note(exit: i32, observed: bool) -> Option<String> {
    let evidence = match (exit, observed) {
        (0, _) => return None,
        (_, true) => "An MSYS program (Git's sh.exe, bash.exe or ssh.exe) was observed inside the Windows sandbox and may have failed to initialize.",
        (-1_073_741_502 | -1_073_741_790, false) => "The contained command returned an initialization/access-denied status (0xC0000142 or 0xC0000022); an MSYS runtime may have failed to initialize.",
        _ => return None,
    };
    Some(format!("{evidence} This does not establish why the command failed. Git for Windows 2.98 or newer runs inside the sandbox; updating avoids this. Otherwise, if the command needs MSYS, request msys_unconfined=true: Once covers this command tree; Session covers later shell command trees. Either grant removes OS file and network containment. Inspect partial effects before rerunning; no automatic retry occurred."))
}

/// A command that asks to run outside the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) struct Launch {
    pub program: PathBuf,
    /// The approved text after the program name, when `program` starts without
    /// the shell that would have read it. Otherwise the shell starts as asked.
    pub tail: Option<String>,
    pub reason: &'static str,
}

/// Why an MSYS launch could not be pinned to its executable.
#[cfg(any(windows, test))]
#[derive(Debug, thiserror::Error)]
pub(crate) enum MsysError {
    #[error("MSYS executable identity unavailable: {0}")]
    Identity(#[source] std::io::Error),
    /// A refusal receipt: the fallback needs one literal command.
    #[error("{0}")]
    CompoundCommand(serde_json::Value),
}

#[cfg(any(windows, test))]
pub(in crate::tools) fn prepare(
    command: &str,
    program: &Path,
    cmd_shell: bool,
    environment: &crate::shell_environment::Environment,
) -> Result<Option<Launch>, MsysError> {
    // An explicitly selected MSYS shell is the root of all the approved
    // source. A command-only grant covers its children; Session command-tree
    // consent is applied before this detector by the permission runner.
    if let Some(shell) = local_file(program) {
        let reason = escape_reason(&shell, &[]).or_else(|| shell_sign_in(&shell, command));
        if let Some(reason) = reason {
            return Ok(Some(Launch {
                program: std::fs::canonicalize(shell).map_err(MsysError::Identity)?,
                tail: None,
                reason,
            }));
        }
    }
    if !cmd_shell {
        return Ok(None);
    }
    if let Some((words, tail)) = grapt_permission::command_safety::literal_windows_command(command)
    {
        let Some(path) = words
            .first()
            .and_then(|name| cmd_program(name, environment))
        else {
            return Ok(None);
        };
        let Some(reason) =
            escape_reason(&path, &words[1..]).or_else(|| shell_sign_in(&path, command))
        else {
            return Ok(None);
        };
        // Words may join across quotes, so the whole text counts.
        if tail.contains(['"', '\'']) && is_cut_off(tail) {
            return Err(refusal(reason, CUT_OFF));
        }
        return Ok(Some(Launch {
            program: std::fs::canonicalize(path).map_err(MsysError::Identity)?,
            tail: Some(tail.to_owned()),
            reason,
        }));
    }
    let escape = |words: &Vec<String>| {
        let path = cmd_program(words.first()?, environment)?;
        escape_reason(&path, &words[1..])
    };
    // cmd.exe's own word rules split `name=value`, which would make a Git
    // setting look like a Git command, so they decide only about the runtime.
    let any = grapt_permission::command_safety::simple_commands(command);
    let whole = grapt_permission::command_safety::posix_commands(command);
    let mut any = any.commands().iter().filter_map(escape);
    let reason = any.find(|reason| *reason == REASON);
    if let Some(reason) = reason.or_else(|| whole.commands().iter().find_map(escape)) {
        return Err(refusal(
            reason,
            if reason == SIGN_IN_REASON {
                "run the remote Git or SSH command as its own call without pipes or redirections, or request msys_unconfined=true"
            } else {
                "MSYS fallback needs one literal command; split the commands or select its shell explicitly"
            },
        ));
    }
    Ok(None)
}

#[cfg(any(windows, test))]
fn refusal(reason: &str, next_step: &str) -> MsysError {
    let receipt = super::degraded(reason);
    MsysError::CompoundCommand(super::failure_value(&receipt, next_step, Some(false)))
}

/// What to do about text an MSYS program would run only the start of.
#[cfg(any(windows, test))]
pub(in crate::tools) const CUT_OFF: &str =
    "MSYS programs silently drop the end of quoted text over 8000 characters; save the script to a file and run that file";

/// MSYS runtimes cut a quoted word after 8186 characters and report success.
#[cfg(any(windows, test))]
fn is_cut_off(text: &str) -> bool {
    text.chars().nth(8000).is_some()
}

/// Whether an MSYS `shell` would run only the start of one of `arguments`.
#[cfg(any(windows, test))]
pub(in crate::tools) fn shell_cuts_off(shell: &Path, arguments: &[String]) -> bool {
    arguments.iter().any(|argument| is_cut_off(argument)) && shell_tail(shell, arguments).is_some()
}

/// Commands `cmd.exe` runs itself. It never searches PATH for these names, so a
/// same-named program there, such as Git's `dir.exe`, is not what would run.
#[cfg(any(windows, test))]
const CMD_BUILTINS: [&str; 43] = [
    "assoc", "break", "call", "cd", "chdir", "cls", "color", "copy", "date", "del", "dir", "echo",
    "endlocal", "erase", "exit", "for", "ftype", "goto", "if", "md", "mkdir", "mklink", "move",
    "path", "pause", "popd", "prompt", "pushd", "rd", "rem", "ren", "rename", "rmdir", "set",
    "setlocal", "shift", "start", "time", "title", "type", "ver", "verify", "vol",
];

/// The program `cmd.exe` would start for `name`, or none for its own commands.
#[cfg(any(windows, test))]
fn cmd_program(name: &str, environment: &crate::shell_environment::Environment) -> Option<PathBuf> {
    if CMD_BUILTINS
        .iter()
        .any(|builtin| name.eq_ignore_ascii_case(builtin))
    {
        return None;
    }
    resolve(name, environment)
}

#[cfg(any(windows, test))]
fn resolve(name: &str, environment: &crate::shell_environment::Environment) -> Option<PathBuf> {
    if name.len() > 8192 || name.contains('\0') {
        return None;
    }
    let candidate = PathBuf::from(name);
    if candidate.is_absolute() {
        return local_file(&candidate);
    }
    // Relative names with a directory are left confined. Resolving them against
    // ambient cwd could classify a different executable from the prepared one.
    if candidate.components().count() != 1 {
        return None;
    }
    let path = environment.iter().find_map(|(key, value)| {
        key.eq_ignore_ascii_case(std::ffi::OsStr::new("PATH"))
            .then_some(value)
    })?;
    let filename = if cfg!(windows) && candidate.extension().is_none() {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    std::env::split_paths(path)
        .filter(|path| path.is_absolute())
        .take(128)
        .find_map(|directory| local_file(&directory.join(&filename)))
}

/// Why this program cannot do its work inside the sandbox, if it cannot.
#[cfg(any(windows, test))]
fn escape_reason(executable: &Path, args: &[String]) -> Option<&'static str> {
    let is_git = executable
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("git.exe"));
    // These installations share the runtime DLL with their executables. A
    // conservative match can ask unnecessarily; it cannot grant anything.
    let runtime = runtime_beside(executable).or_else(|| {
        if !is_git || is_native_readonly_git(args) {
            return None;
        }
        // Git for Windows' native launcher starts MSYS ssh, Bash and hooks. The
        // grant describes the whole command and its children, not just git.exe.
        executable
            .ancestors()
            .skip(1)
            .take(4)
            .find_map(|root| local_file(&root.join("usr/bin/msys-2.0.dll")))
    })?;
    if !runs_contained(&runtime) {
        return Some(REASON);
    }
    let signs_in = if is_git {
        may_reach_a_remote(args)
    } else {
        let name = executable.file_name().and_then(std::ffi::OsStr::to_str);
        name.is_some_and(|name| SIGN_IN_PROGRAMS.contains(&program_name(name).as_str()))
    };
    signs_in.then_some(SIGN_IN_REASON)
}

/// Programs that read the sign-in details the sandbox hides.
#[cfg(any(windows, test))]
const SIGN_IN_PROGRAMS: [&str; 6] = ["ssh", "scp", "sftp", "ssh-add", "ssh-copy-id", "rsync"];

/// A command word without its directory or `.exe`.
#[cfg(any(windows, test))]
fn program_name(word: &str) -> String {
    let file = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let name = file.to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}

#[cfg(any(windows, test))]
fn runtime_beside(executable: &Path) -> Option<PathBuf> {
    let parent = executable.parent()?;
    ["msys-2.0.dll", "cygwin1.dll"]
        .iter()
        .find_map(|name| local_file(&parent.join(name)))
}

/// `arguments` quoted by the rules an MSYS `shell` reads them with, or none for
/// another program. The usual Windows rules would let it halve backslashes and
/// expand the patterns and quotes of a script without blanks.
#[cfg(any(windows, test))]
pub(in crate::tools) fn shell_tail(shell: &Path, arguments: &[String]) -> Option<String> {
    // Git's `bin` launchers pass their command line on to the real shell.
    let launcher = || local_file(&shell.parent()?.parent()?.join("usr/bin/msys-2.0.dll"));
    runtime_beside(shell).or_else(launcher)?;
    let quoted = arguments.iter().map(|argument| {
        let escaped = argument.replace('\\', r"\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    });
    Some(quoted.collect::<Vec<_>>().join(" "))
}

/// Whether `source`, given to an MSYS shell, names a command that may sign in.
/// The shell itself runs contained; the commands it starts decide.
#[cfg(any(windows, test))]
fn shell_sign_in(shell: &Path, source: &str) -> Option<&'static str> {
    runtime_beside(shell)?;
    let reading = grapt_permission::command_safety::posix_commands(source);
    let signs_in = reading.commands().iter().any(|words| {
        let Some((program, args)) = words.split_first() else {
            return false;
        };
        let name = program_name(program);
        SIGN_IN_PROGRAMS.contains(&name.as_str()) || (name == "git" && may_reach_a_remote(args))
    });
    signs_in.then_some(SIGN_IN_REASON)
}

/// Git commands that work on the local repository alone. Aliases and commands
/// Git adds later are absent, so they ask rather than fail to sign in.
#[cfg(any(windows, test))]
const LOCAL_GIT: &[&str] = &[
    "add",
    "am",
    "annotate",
    "apply",
    "bisect",
    "blame",
    "branch",
    "bundle",
    "cat-file",
    "check-attr",
    "check-ignore",
    "checkout",
    "checkout-index",
    "cherry",
    "cherry-pick",
    "clean",
    "commit",
    "commit-tree",
    "config",
    "count-objects",
    "describe",
    "diff",
    "diff-files",
    "diff-index",
    "diff-tree",
    "difftool",
    "for-each-ref",
    "format-patch",
    "fsck",
    "gc",
    "grep",
    "hash-object",
    "help",
    "init",
    "interpret-trailers",
    "log",
    "ls-files",
    "ls-tree",
    "merge",
    "merge-base",
    "merge-file",
    "merge-tree",
    "mergetool",
    "mv",
    "name-rev",
    "notes",
    "pack-refs",
    "prune",
    "range-diff",
    "read-tree",
    "rebase",
    "reflog",
    "repack",
    "replace",
    "rerere",
    "reset",
    "restore",
    "rev-list",
    "rev-parse",
    "revert",
    "rm",
    "shortlog",
    "show",
    "show-branch",
    "show-ref",
    "sparse-checkout",
    "stage",
    "stash",
    "status",
    "switch",
    "symbolic-ref",
    "tag",
    "update-index",
    "update-ref",
    "var",
    "verify-commit",
    "verify-tag",
    "version",
    "whatchanged",
    "worktree",
    "write-tree",
];

/// Whether a Git command may sign in to a remote repository.
#[cfg(any(windows, test))]
fn may_reach_a_remote(args: &[String]) -> bool {
    let mut words = args.iter().map(String::as_str);
    while let Some(word) = words.next() {
        match word {
            "-c" | "-C" | "--config-env" | "--git-dir" | "--work-tree" | "--namespace"
            | "--super-prefix" | "--attr-source" => {
                words.next();
            }
            _ if word.starts_with('-') => {}
            // Git accepts any unambiguous start of a long option.
            "archive" => return words.any(|word| word.starts_with("--r")),
            "remote" => {
                return words.any(|word| {
                    matches!(word, "update" | "show" | "prune" | "set-head")
                        || word.starts_with("--f")
                        || (word.starts_with('-') && !word.starts_with("--") && word.contains('f'))
                });
            }
            _ => return !LOCAL_GIT.contains(&word),
        }
    }
    false
}

/// The Windows call an MSYS runtime uses to find a container's own object
/// namespace. Runtimes without it cannot start inside the sandbox.
#[cfg(any(windows, test))]
const CONTAINER_NAMESPACE_CALL: &[u8] = b"RtlGetAppContainerNamedObjectPath";

/// The largest runtime examined; released ones are 3 to 20 MiB.
#[cfg(any(windows, test))]
const MAX_RUNTIME_BYTES: u64 = 64 * 1024 * 1024;

/// Whether an MSYS runtime starts inside the Windows sandbox, as the one in Git
/// for Windows 2.98 and newer does. A wrong yes only leaves a command contained
/// that then fails; a linked, unreadable or oversized runtime counts as no.
#[cfg(any(windows, test))]
pub(in crate::tools) fn runs_contained(runtime: &Path) -> bool {
    type Seen = BTreeMap<PathBuf, (u64, std::time::SystemTime, bool)>;
    static SEEN: Mutex<Seen> = Mutex::new(BTreeMap::new());
    // One open file supplies the kind, the size, the time and the bytes.
    let Ok((file, metadata, modified)) = open_unfollowed(runtime).and_then(|file| {
        let metadata = file.metadata()?;
        let modified = metadata.modified()?;
        Ok((file, metadata, modified))
    }) else {
        return false;
    };
    if !is_plain_file(&metadata) {
        return false;
    }
    let length = metadata.len();
    if let Some((seen_length, seen_modified, contained)) = crate::tools::lock(&SEEN).get(runtime) {
        if (*seen_length, *seen_modified) == (length, modified) {
            return *contained;
        }
    }
    let contained = if length <= MAX_RUNTIME_BYTES {
        match names_container_call(file.take(MAX_RUNTIME_BYTES)) {
            Ok(found) => found,
            Err(_) => return false,
        }
    } else {
        false
    };
    let mut seen = crate::tools::lock(&SEEN);
    // A machine has a handful of installations; start over rather than grow.
    if seen.len() >= 16 {
        seen.clear();
    }
    seen.insert(runtime.to_path_buf(), (length, modified, contained));
    contained
}

/// Open the entry itself: a link or cloud placeholder is not followed.
#[cfg(windows)]
fn open_unfollowed(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    options.open(path)
}

#[cfg(windows)]
fn is_plain_file(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

// Only Windows has this sandbox; other systems build the detector for its tests.
#[cfg(all(test, not(windows)))]
fn open_unfollowed(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

#[cfg(all(test, not(windows)))]
fn is_plain_file(metadata: &std::fs::Metadata) -> bool {
    metadata.is_file()
}

/// Search for the call name in one small buffer, keeping enough of each read
/// to recognize a name that the next one completes.
#[cfg(any(windows, test))]
fn names_container_call(mut runtime: impl Read) -> std::io::Result<bool> {
    const NAME: &[u8] = CONTAINER_NAMESPACE_CALL;
    let mut buffer = vec![0; 64 * 1024];
    let mut kept = 0;
    loop {
        let read = match runtime.read(&mut buffer[kept..]) {
            Ok(0) => return Ok(false),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let filled = kept + read;
        if buffer[..filled]
            .windows(NAME.len())
            .any(|part| part == NAME)
        {
            return Ok(true);
        }
        kept = filled.min(NAME.len() - 1);
        buffer.copy_within(filled - kept..filled, 0);
    }
}

/// The file at `path`, with every link on the way resolved here instead of by
/// the system, so a link to a network path is recognized without following it.
#[cfg(any(windows, test))]
pub(in crate::tools) fn local_file(path: &Path) -> Option<PathBuf> {
    let mut path = path.to_path_buf();
    'links: for _ in 0..16 {
        if !on_local_disk(&path) {
            return None;
        }
        // From the root down: nothing below a link, or below an entry that
        // cannot be read, is looked at through it.
        let mut reached = PathBuf::new();
        let mut steps = path.components();
        while let Some(step) = steps.next() {
            use std::path::Component;
            match step {
                // Alone, a drive letter means that drive's current directory.
                Component::Prefix(_) => {
                    reached.push(step);
                    continue;
                }
                Component::CurDir => continue,
                Component::ParentDir => {
                    reached.pop();
                    continue;
                }
                Component::RootDir | Component::Normal(_) => reached.push(step),
            }
            if std::fs::symlink_metadata(&reached).ok()?.is_symlink() {
                let target = reached.parent()?.join(std::fs::read_link(&reached).ok()?);
                path = target.join(steps.as_path());
                continue 'links;
            }
        }
        let found = std::fs::symlink_metadata(&reached).is_ok_and(|entry| entry.is_file());
        return found.then_some(reached);
    }
    None
}

/// Looking at a network path contacts its server, which nobody has approved yet.
#[cfg(any(windows, test))]
fn on_local_disk(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    match path.components().next() {
        Some(Component::Prefix(prefix)) => {
            // `C:file` depends on a current directory that is not checked here.
            path.has_root() && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        }
        Some(_) | None => !cfg!(windows),
    }
}

/// Pure local read-only Git inspection commands run inside Git for Windows'
/// native MinGW `git.exe` without launching MSYS `sh.exe`, `ssh.exe`, or hooks.
#[cfg(any(windows, test))]
fn is_native_readonly_git(args: &[String]) -> bool {
    let mut index = 0;
    while let Some(word) = args.get(index) {
        let text = word.as_str();
        if !text.starts_with('-') {
            break;
        }
        match text {
            // Config overrides can inject custom pagers, diff helpers, or aliases.
            "-c" | "--config-env" => return false,
            _ if text.starts_with("-c") || text.starts_with("--config-env=") => return false,
            "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" => {
                if args.get(index + 1).is_none() {
                    return false;
                }
                index += 2;
            }
            "-P"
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
            _ => return false,
        }
    }
    let Some(subcommand) = args.get(index).map(String::as_str) else {
        return args
            .iter()
            .any(|word| matches!(word.as_str(), "--version" | "-v" | "--help" | "-h"));
    };
    let rest = &args[index + 1..];
    match subcommand {
        "status" | "log" | "diff" | "diff-files" | "diff-index" | "diff-tree" | "show"
        | "show-ref" | "rev-list" | "rev-parse" | "describe" | "shortlog" | "blame"
        | "ls-files" | "ls-tree" | "cat-file" | "merge-base" | "for-each-ref" | "check-ignore"
        | "version" => !has_write_or_external_helper_flag(rest),
        "grep" => !has_write_or_external_helper_flag(rest) && !has_grep_pager_flag(rest),
        "branch" => is_readonly_git_branch(rest),
        "reflog" => !rest
            .iter()
            .any(|word| matches!(word.as_str(), "expire" | "delete")),
        _ => false,
    }
}

#[cfg(any(windows, test))]
fn has_write_or_external_helper_flag(rest: &[String]) -> bool {
    rest.iter().any(|word| {
        let w = word.as_str();
        matches!(w, "--output" | "--ext-diff" | "--textconv") || w.starts_with("--output=")
    })
}

#[cfg(any(windows, test))]
fn has_grep_pager_flag(rest: &[String]) -> bool {
    rest.iter().any(|word| {
        let w = word.as_str();
        matches!(w, "-O" | "--open-files-in-pager")
            || w.starts_with("-O")
            || w.starts_with("--open-files-in-pager=")
    })
}

#[cfg(any(windows, test))]
fn is_readonly_git_branch(rest: &[String]) -> bool {
    let mut list_mode = false;
    let mut i = 0;
    while let Some(word) = rest.get(i).map(String::as_str) {
        if word == "--list" || word == "-l" {
            list_mode = true;
            i += 1;
        } else if matches!(
            word,
            "-a" | "--all"
                | "-r"
                | "--remotes"
                | "-v"
                | "-vv"
                | "--verbose"
                | "-q"
                | "--quiet"
                | "--show-current"
                | "--color"
                | "--no-color"
                | "--column"
                | "--no-column"
                | "--no-merged"
                | "--merged"
                | "--abbrev"
                | "--no-abbrev"
        ) || [
            "--color=",
            "--column=",
            "--format=",
            "--sort=",
            "--contains=",
            "--no-contains=",
            "--merged=",
            "--no-merged=",
            "--points-at=",
            "--abbrev=",
        ]
        .iter()
        .any(|prefix| word.starts_with(prefix))
        {
            i += 1;
        } else if matches!(
            word,
            "--format" | "--sort" | "--contains" | "--no-contains" | "--points-at"
        ) {
            if rest.get(i + 1).is_none() {
                return false;
            }
            i += 2;
        } else if list_mode && !word.starts_with('-') {
            // Patterns after `--list` only filter output.
            i += 1;
        } else {
            // Positional arguments without `--list` create a branch; other flags may mutate.
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_msys_grant_cannot_unconfine_a_sibling_command() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = std::env::temp_dir().join(format!("grapt-msys-scope-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let program = root.join("bash.exe");
        std::fs::write(&program, b"fixture; never executed")?;
        std::fs::write(root.join("msys-2.0.dll"), b"fixture; never loaded")?;
        let environment =
            crate::shell_environment::Environment::parent().map_err(|e| e.to_string())?;
        let source = format!("\"{}\" -c true", program.display());
        let native_shell = std::env::current_exe()?;
        let launch = prepare(&source, &native_shell, true, &environment)?
            .ok_or("literal MSYS invocation was not recognized")?;
        assert_eq!(launch.program, std::fs::canonicalize(&program)?);
        assert_eq!(launch.tail.as_deref(), Some("-c true"));
        for extra in [" && echo sibling", " | echo sibling", " > redirected"] {
            assert!(prepare(&(source.clone() + extra), &native_shell, true, &environment).is_err());
        }
        let selected = prepare("echo a && echo b", &program, false, &environment)?;
        assert_eq!(selected.ok_or("selected MSYS shell")?.tail, None);
        let script = ["-c".to_owned(), r#"x='a;b';echo "\\*""#.to_owned()];
        let tail = r#""-c" "x='a;b';echo \"\\\\*\"""#;
        assert_eq!(shell_tail(&program, &script).as_deref(), Some(tail));
        assert_eq!(shell_tail(&native_shell, &script), None);
        for (length, cut_off) in [(7990, false), (8001, true)] {
            let long = "é".repeat(length);
            let arguments = ["-c".to_owned(), long.clone()];
            assert_eq!(shell_cuts_off(&program, &arguments), cut_off);
            assert!(!shell_cuts_off(&native_shell, &arguments));
            let direct = format!("{source} \"{long}\"");
            let direct = prepare(&direct, &native_shell, true, &environment);
            assert_eq!(direct.is_err(), cut_off, "{length}");
        }
        assert!(prepare("echo ordinary", &native_shell, true, &environment)?.is_none());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn cmd_builtins_are_not_mistaken_for_same_named_programs_on_path(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("grapt-msys-builtin-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        for name in ["dir", "mkdir", "cat"] {
            std::fs::write(
                root.join(format!("{name}{suffix}")),
                b"fixture; never executed",
            )?;
        }
        std::fs::write(root.join("msys-2.0.dll"), b"fixture; never loaded")?;
        let environment = crate::shell_environment::Environment::filtered_parent([(
            "PATH".into(),
            root.clone().into_os_string(),
        )])?;
        let shell = std::env::current_exe()?;
        let detect = |command: &str| prepare(command, &shell, true, &environment);
        for command in ["dir /a", "DIR /b", "mkdir out", "dir /a && mkdir out"] {
            assert!(detect(command)?.is_none(), "cmd runs {command} itself");
        }
        // A real MSYS program is still recognized, alone and beside a built-in.
        assert!(detect("cat notes.txt")?.is_some());
        assert!(detect("dir /a && cat notes.txt").is_err());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn a_runtime_that_starts_contained_needs_no_consent_until_it_is_replaced(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("grapt-msys-new-{}", std::process::id()));
        let programs = root.join("usr/bin");
        std::fs::create_dir_all(&programs)?;
        let (bash, git) = (programs.join("bash.exe"), root.join("cmd/git.exe"));
        let runtime = programs.join("msys-2.0.dll");
        let asks = || {
            let git = |line: &str| {
                let words: Vec<_> = line.split(' ').map(str::to_owned).collect();
                escape_reason(&git, &words)
            };
            [
                escape_reason(&bash, &[]),
                git("-c user.name=push commit -m x"),
                git("-C repo push origin main"),
                escape_reason(&programs.join("ssh.exe"), &[]),
            ]
        };
        std::fs::write(
            &runtime,
            [b"MZ\0", CONTAINER_NAMESPACE_CALL, b"\0"].concat(),
        )?;
        let sign_in = Some(SIGN_IN_REASON);
        assert_eq!(asks(), [None, None, sign_in, sign_in]);
        // The name is found when two reads split it, and never past the bound.
        let mut split = vec![0; 64 * 1024 - 5];
        split.extend_from_slice(CONTAINER_NAMESPACE_CALL);
        assert!(names_container_call(split.as_slice())?);
        std::fs::File::create(&runtime)?.set_len(MAX_RUNTIME_BYTES + 1)?;
        assert_eq!(
            asks(),
            [Some(REASON); 4],
            "an oversized runtime was trusted"
        );
        assert!(!on_local_disk(Path::new(r"\\server\share\bash.exe")) || !cfg!(windows));
        std::fs::write(&runtime, b"MZ\0 an older runtime")?;
        assert_eq!(
            asks(),
            [Some(REASON); 4],
            "a downgrade kept the earlier answer"
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn a_sign_in_is_asked_for_however_git_is_reached() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("grapt-msys-signin-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let (bash, git) = (root.join("bash.exe"), root.join("git.exe"));
        for program in [&bash, &git] {
            std::fs::write(program, b"fixture; never executed")?;
        }
        std::fs::write(root.join("msys-2.0.dll"), CONTAINER_NAMESPACE_CALL)?;
        let environment = crate::shell_environment::Environment::parent()?;
        let native = std::env::current_exe()?;
        for (source, asks) in [
            ("git add . && git commit -m push", false),
            ("git --attr-source HEAD status", false),
            ("git remote -v", false),
            ("git -c user.name=t -c user.email=e commit -qm push", false),
            ("git -c user.name=t push", true),
            ("git -c core.bare push stage", true),
            ("git -c color.ui=false --no-pager diff", false),
            ("git -c user.name=t -C repo commit -m x", false),
            ("git -c a.b=c remote -v", false),
            ("git -c a.b=c archive HEAD", false),
            ("git -cuser.name=t commit -m x", false),
            ("git archive HEAD", false),
            ("git add . && git push", true),
            ("cd repo; /usr/bin/git.exe -C sub fetch", true),
            ("git --attr-source commit push", true),
            ("git remote add -f up url", true),
            ("git archive --remote=up HEAD", true),
            ("git my-alias", true),
            ("ssh host true", true),
        ] {
            let expected = asks.then_some(SIGN_IN_REASON);
            let selected = prepare(source, &bash, false, &environment)?;
            assert_eq!(
                selected.map(|launch| launch.reason),
                expected,
                "selected: {source}"
            );
            let nested = format!("\"{}\" -c \"{source}\"", bash.display());
            let nested = prepare(&nested, &native, true, &environment)?;
            assert_eq!(
                nested.map(|launch| launch.reason),
                expected,
                "nested: {source}"
            );
        }
        // Programs read their command line by rules of their own, so the
        // approved text reaches them exactly as it was written.
        std::fs::write(root.join("rm.exe"), b"fixture; never executed")?;
        std::fs::write(root.join("msys-2.0.dll"), b"an older runtime")?;
        for tail in [
            "-c a.b=true push --force-with-lease=main:abc x,y \"a b\" \"\"",
            "'a \"b c\"' \"x * y\" \"*.txt\" *.txt",
            "-c 'echo \"a;pwd\" c'",
        ] {
            let direct = format!("\"{}\"  {tail}", root.join("rm.exe").display());
            let launch = prepare(&direct, &native, true, &environment)?.ok_or("direct launch")?;
            assert_eq!(launch.tail.as_deref(), Some(tail));
        }
        std::fs::write(root.join("msys-2.0.dll"), CONTAINER_NAMESPACE_CALL)?;
        let local = format!("\"{}\" -c a.b=true commit && echo done", git.display());
        assert!(prepare(&local, &native, true, &environment)?.is_none());
        let compound = format!("\"{}\" add . && \"{0}\" push", git.display());
        let refusal = prepare(&compound, &native, true, &environment);
        assert!(refusal.is_err_and(|error| error.to_string().contains("as its own call")));
        assert_eq!(escape_reason(&git, &["push".into()]), Some(SIGN_IN_REASON));
        assert_eq!(escape_reason(&git, &["commit".into()]), None);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn links_are_followed_only_on_this_computer() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("grapt-msys-link-{}", std::process::id()));
        std::fs::create_dir_all(root.join("real/usr/bin"))?;
        std::fs::create_dir(root.join("real/cmd"))?;
        std::fs::write(root.join("real/usr/bin/msys-2.0.dll"), b"an older runtime")?;
        std::fs::write(root.join("real/cmd/git.exe"), b"fixture; never executed")?;
        // A shell is resolved to a canonical path, which is `\\?\` on Windows.
        let launcher = std::fs::canonicalize(root.join("real/cmd/git.exe"))?;
        assert!(shell_tail(&launcher, &[]).is_some());
        for (link, target) in [("folder", "real"), ("chain", "folder"), ("loop", "loop")] {
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, root.join(link))?;
            // A junction needs no privilege, and stores a `\\?\` target.
            #[cfg(windows)]
            std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J", link, target])
                .current_dir(&root)
                .output()?;
        }
        for (path, found) in [
            ("real/cmd/git.exe", true),
            ("chain/cmd/git.exe", true),
            ("chain/usr/../cmd/./git.exe", true),
            ("loop/cmd/git.exe", false),
            ("real/none/git.exe", false),
            ("real/cmd", false),
        ] {
            let git = local_file(&root.join(path));
            assert_eq!(git.is_some(), found, "{path}");
            let Some(git) = git else { continue };
            assert_eq!(
                std::fs::canonicalize(&git)?,
                std::fs::canonicalize(root.join("real/cmd/git.exe"))?
            );
            // Its runtime is found from there, and reading Git needs none.
            assert_eq!(escape_reason(&git, &["push".into()]), Some(REASON));
            assert_eq!(escape_reason(&git, &["status".into()]), None);
        }
        assert!(!cfg!(windows) || !on_local_disk(Path::new(r"C:sub\bash.exe")));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn readonly_git_commands_do_not_require_msys_escape() {
        let ok_cases: &[&[&str]] = &[
            &["status", "--short"],
            &["log", "--oneline", "-12"],
            &["rev-list", "--count", "HEAD"],
            &["diff", "--stat"],
            &["-C", "repo", "--no-pager", "show", "HEAD"],
            &["branch", "--list"],
            &["--version"],
        ];
        for args in ok_cases {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                is_native_readonly_git(&owned),
                "expected native read-only git for {args:?}"
            );
        }
        let msys_cases: &[&[&str]] = &[
            &["push", "origin", "main"],
            &["fetch", "origin"],
            &["commit", "-m", "msg"],
            &["rebase", "main"],
            &["-c", "core.pager=sh", "status"],
            &["-p", "status"],
            &["--paginate", "log"],
            &["diff", "--output=out.patch"],
            &["diff", "--output", "out.patch"],
            &["diff", "--ext-diff"],
            &["log", "--textconv"],
            &["grep", "--open-files-in-pager", "foo"],
            &["grep", "-O", "foo"],
            &["help", "status"],
            &["branch", "new-branch"],
            &["branch", "-D", "old"],
            &["reflog", "expire"],
            &[],
        ];
        for args in msys_cases {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                !is_native_readonly_git(&owned),
                "expected MSYS check for {args:?}"
            );
        }
    }
}
