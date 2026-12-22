//! Compatibility detection is only a reason to ASK for an unconfined grant.
//! It never authorizes a command or retries an effect that may have executed.
use super::*;

pub(in crate::tools) const REASON: &str = "msys runtime needs a named-object namespace";
pub(in crate::tools) const SESSION_REASON: &str =
    "session MSYS grant: command and all children run without OS containment";
#[cfg(windows)]
pub(in crate::tools) fn failure_note(exit: i32, observed: bool) -> Option<String> {
    let evidence = match (exit, observed) {
        (0, _) => return None,
        (_, true) => "An MSYS program (Git's sh.exe, bash.exe or ssh.exe) was observed inside the Windows sandbox and may have failed to initialize.",
        (-1_073_741_502 | -1_073_741_790, false) => "The contained command returned an initialization/access-denied status (0xC0000142 or 0xC0000022); an MSYS runtime may have failed to initialize.",
        _ => return None,
    };
    Some(format!("{evidence} This does not establish why the command failed. If it needs MSYS, request msys_unconfined=true: Once covers this command tree; Session covers later shell command trees. Either grant removes OS file and network containment. Inspect partial effects before rerunning; no automatic retry occurred."))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) struct Launch {
    pub program: PathBuf,
    pub arguments: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) struct Mode {
    pub launch: Launch,
    pub whole_command: bool,
    pub session_granted: bool,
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
    arguments: &[String],
    cmd_shell: bool,
    environment: &crate::shell_environment::Environment,
) -> Result<Option<Launch>, MsysError> {
    // An explicitly selected MSYS shell is the root of all the approved
    // source. A command-only grant covers its children; Session command-tree
    // consent is applied before this detector by the permission runner.
    if requires_namespace(program) {
        return Ok(Some(Launch {
            program: std::fs::canonicalize(program).map_err(MsysError::Identity)?,
            arguments: arguments.to_vec(),
        }));
    }
    if !cmd_shell {
        return Ok(None);
    }
    if let Some(words) = grapt_permission::command_safety::literal_windows_argv(command) {
        if let Some(path) = words
            .first()
            .and_then(|name| cmd_program(name, environment))
        {
            if requires_namespace_for(&path, &words[1..]) {
                return Ok(Some(Launch {
                    program: std::fs::canonicalize(path).map_err(MsysError::Identity)?,
                    arguments: words.into_iter().skip(1).collect(),
                }));
            }
        }
        return Ok(None);
    }
    let reading = grapt_permission::command_safety::simple_commands(command);
    if reading.commands().iter().any(|words| {
        words
            .first()
            .and_then(|name| cmd_program(name, environment))
            .is_some_and(|path| requires_namespace_for(&path, &words[1..]))
    }) {
        return Err(MsysError::CompoundCommand(super::failure_value(
            &super::degraded(REASON),
            "MSYS fallback needs one literal command; split the commands or select its shell explicitly",
            Some(false),
        )));
    }
    Ok(None)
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
        return candidate.is_file().then_some(candidate);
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
        .map(|directory| directory.join(&filename))
        .find(|path| path.is_file())
}

#[cfg(any(windows, test))]
fn requires_namespace(executable: &Path) -> bool {
    requires_namespace_for(executable, &[])
}

#[cfg(any(windows, test))]
fn requires_namespace_for(executable: &Path, args: &[String]) -> bool {
    let Some(parent) = executable.parent() else {
        return false;
    };
    // These installations share the runtime DLL with their executables. A
    // conservative match can ask unnecessarily; it cannot grant anything.
    if ["msys-2.0.dll", "cygwin1.dll"]
        .iter()
        .any(|name| parent.join(name).is_file())
    {
        return true;
    }
    if !executable
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(std::ffi::OsStr::new("git.exe")))
    {
        return false;
    }
    if is_native_readonly_git(args) {
        return false;
    }
    // Git for Windows' native launcher starts MSYS ssh, Bash and hooks. The
    // grant describes the whole command and its children, not just git.exe.
    parent
        .ancestors()
        .take(4)
        .any(|root| root.join("usr/bin/msys-2.0.dll").is_file())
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
        let launch = prepare(&source, &native_shell, &[], true, &environment)?
            .ok_or("literal MSYS invocation was not recognized")?;
        assert_eq!(launch.program, std::fs::canonicalize(&program)?);
        assert_eq!(launch.arguments, ["-c", "true"]);
        for extra in [" && echo sibling", " | echo sibling", " > redirected"] {
            assert!(prepare(
                &(source.clone() + extra),
                &native_shell,
                &[],
                true,
                &environment
            )
            .is_err());
        }
        let script = "echo first && echo child";
        let arguments = vec!["-c".into(), script.into()];
        let selected = prepare(script, &program, &arguments, false, &environment)?
            .ok_or("selected MSYS shell lost its invocation")?;
        assert_eq!(selected.arguments, arguments);
        assert!(prepare("echo ordinary", &native_shell, &[], true, &environment)?.is_none());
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
        let detect = |command: &str| prepare(command, &shell, &[], true, &environment);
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
