//! The `grapt` command line, from one invocation to its exit status.
//!
//! The order is fixed: the volatile-run choice precedes everything that can
//! write profile or installation state, then the bundled StateEngine name,
//! focused help, installation redirects and verbs, and only then the
//! terminal, `serve` or a parsed command. A [`Host`] may serve the terminal,
//! `serve` and any service a command would start; the standalone host starts
//! child processes instead.
//!
//! [`main`] creates the runtime itself, so a binary with its own synchronous
//! `fn main` can dispatch process helpers first and enter here after. The
//! installation's shared guard is held until the host has stopped what it
//! started, and released as [`run`] returns, just before the process exits.
use std::ffi::OsString;

use crate::host::Host;
use crate::{command_error_exit, execute_with, CliCommand};

/// One process invocation: its program name and arguments, unparsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    program: Option<OsString>,
    arguments: Vec<OsString>,
}

impl Invocation {
    /// This process's own invocation.
    pub fn from_env() -> Self {
        let mut arguments = std::env::args_os();
        Self {
            program: arguments.next(),
            arguments: arguments.collect(),
        }
    }

    pub fn new<A: Into<OsString>>(
        program: impl Into<OsString>,
        arguments: impl IntoIterator<Item = A>,
    ) -> Self {
        Self {
            program: Some(program.into()),
            arguments: arguments.into_iter().map(Into::into).collect(),
        }
    }
}

/// Run `invocation` under `host` on a new multi-thread runtime, then exit
/// with its status.
pub fn main(invocation: Invocation, host: Host) -> ! {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("grapt: the async runtime cannot start: {:?}", error.kind());
            std::process::exit(2);
        }
    };
    let code = runtime.block_on(run(invocation, host));
    // Exit without joining runtime threads: a run cancelled while its stdout
    // reader was not draining leaves one blocked in that write.
    std::process::exit(code)
}

/// `invocation`'s exit status, run under `host` on the caller's runtime.
pub async fn run(invocation: Invocation, host: Host) -> i32 {
    let Invocation {
        program,
        arguments: raw,
    } = invocation;
    let arguments: Vec<String> = match raw.iter().cloned().map(OsString::into_string).collect() {
        Ok(arguments) => arguments,
        Err(_) => {
            return i32::from(command_error_exit(
                &"command arguments must be valid Unicode",
            ))
        }
    };
    // Ephemeral policy is chosen before even installation preparation: that
    // normal path can write profiles, logs and registration/installation state.
    if let Some(command) = crate::command::ephemeral::parse_early(&arguments) {
        let code = i32::from(match command {
            Ok(command) => execute_with(command, &host).await,
            Err(error) => command_error_exit(&error),
        });
        // No installation guard is held here.
        return host.finish(code).await.0;
    }
    #[cfg(any(target_os = "linux", windows))]
    if let Some(code) = bundled(program.as_deref(), &raw).await {
        return code;
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = program;
    // Standalone command help precedes installation and profile discovery.
    let help = arguments
        .split_first()
        .and_then(|(command, rest)| crate::command::help::parse(command, rest));
    if let Some(topic) = help {
        return i32::from(execute_with(CliCommand::FocusedHelp(topic), &host).await);
    }
    // These commands inspect the running executable or print shell source.
    // They also work when installation preparation would refuse.
    if matches!(
        arguments.first().map(String::as_str),
        Some("doctor" | "completions")
    ) {
        return i32::from(parsed(arguments, &host).await);
    }
    #[cfg(windows)]
    if let Some(code) = redirect_installed(&raw).await {
        return code;
    }
    if arguments.first().is_some_and(|value| {
        matches!(
            value.as_str(),
            "update" | "revert" | "uninstall" | "recover-sign-in"
        )
    }) {
        return match crate::installation::run(&arguments).await {
            Ok(message) => {
                println!("{message}");
                0
            }
            Err(error) => {
                eprintln!("grapt: {error}");
                2
            }
        };
    }
    #[cfg(any(target_os = "linux", windows))]
    let prefix_guard = match prepare(&raw).await {
        Ok(guard) => guard,
        Err(code) => return code,
    };
    let code = i32::from(dispatch(arguments, &host).await);
    // The host's services stop while the guard is held.
    let (code, detached) = host.finish(code).await;
    #[cfg(any(target_os = "linux", windows))]
    release(prefix_guard, detached);
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = detached;
    code
}

/// Release the installation's shared `guard`, unless a host's service may
/// still be running on a detached thread. That guard is then held until the
/// process exits, which ends the thread and releases the lock together, so
/// no update replaces the installation under it.
#[cfg(any(target_os = "linux", windows))]
fn release<G>(guard: G, detached: bool) {
    if detached {
        std::mem::forget(guard);
    } else {
        drop(guard);
    }
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests;

/// The terminal, the interface, `serve`, or the parsed command.
async fn dispatch(arguments: Vec<String>, host: &Host) -> u8 {
    match arguments.first().map(String::as_str) {
        None => terminal(&[], host).await,
        Some("code") => terminal(&arguments[1..], host).await,
        Some("tui") => interface(&arguments[1..], host).await,
        Some("serve") => match host.serve(&arguments[1..]).await {
            Some(code) => code,
            // The standalone CLI refuses `serve` with its replacement.
            None => parsed(arguments, host).await,
        },
        Some(_) => parsed(arguments, host).await,
    }
}

async fn parsed(arguments: Vec<String>, host: &Host) -> u8 {
    match CliCommand::parse(arguments) {
        Ok(command) => execute_with(command, host).await,
        Err(error) => command_error_exit(&error),
    }
}

/// The installation's shared guard, held while the command runs, after an
/// inactive build has handed the invocation to the active one.
#[cfg(any(target_os = "linux", windows))]
async fn prepare(
    raw: &[OsString],
) -> Result<Option<grapt_service::installation::PrefixGuard>, i32> {
    let start = match crate::installation::prepare() {
        Ok(start) => start,
        Err(error) => {
            eprintln!("grapt: {error}");
            return Err(2);
        }
    };
    if let Some(binary) = start.redirect {
        // The active build is this same command run by the same caller: a
        // seat keeps its identity, and every service it starts scrubs its own.
        let status = tokio::process::Command::new(binary)
            .args(raw)
            .status()
            .await;
        return Err(match status {
            Ok(status) => status.code().unwrap_or(2),
            Err(error) => {
                eprintln!("grapt: active build cannot start: {:?}", error.kind());
                2
            }
        });
    }
    Ok(start.guard)
}

/// The status of the active build, when this process is the fixed Windows
/// launcher started with a server verb: like every command line invocation,
/// the server runs from the active build, whose server takes the installation
/// guard itself. The environment passes unchanged, so that server applies its
/// own launch checks. A volatile `serve-ephemeral` never takes the guard and
/// runs here. Off Windows, and for any other binary, `None`.
pub fn server_redirect(raw: &[OsString]) -> Option<i32> {
    #[cfg(windows)]
    {
        if raw.first().is_some_and(|verb| verb == "serve-ephemeral") {
            return None;
        }
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("grapt: the async runtime cannot start: {:?}", error.kind());
                return Some(2);
            }
        };
        let redirected = runtime.block_on(crate::installation::windows_redirect(raw));
        match redirected {
            Ok(code) => code,
            Err(error) => {
                eprintln!("grapt: {error}");
                Some(2)
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = raw;
        None
    }
}

/// The bundled StateEngine command's status, when this program is it.
#[cfg(any(target_os = "linux", windows))]
async fn bundled(program: Option<&std::ffi::OsStr>, raw: &[OsString]) -> Option<i32> {
    let name = std::path::Path::new(program?).file_name()?;
    let bundled =
        name == "se" || cfg!(windows) && name.to_string_lossy().eq_ignore_ascii_case("se.exe");
    if !bundled {
        return None;
    }
    Some(match crate::installation::bundled_stateengine(raw).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("se: {error}");
            2
        }
    })
}

/// The status of an installation worker or of the installed build this
/// invocation was handed to, if either ran.
#[cfg(windows)]
async fn redirect_installed(raw: &[OsString]) -> Option<i32> {
    if raw
        .first()
        .is_some_and(|value| value == "--installation-user-path")
    {
        return Some(crate::installation::user_path_worker());
    }
    match crate::installation::windows_redirect(raw).await {
        Ok(Some(code)) => Some(code),
        Ok(None) => None,
        Err(error) => {
            eprintln!("grapt: {error}");
            Some(2)
        }
    }
}

/// The interface's own arguments, for a launcher holding a profile and
/// Session. The interface reports its own usage and refusals.
/// It starts nothing: only `grapt code`, once the profile is trusted, starts
/// StateEngine, and this interface uses a host already running.
async fn interface(arguments: &[String], host: &Host) -> u8 {
    let arguments = arguments.iter().map(std::ffi::OsString::from).collect();
    match crate::client::terminal::interface(arguments, host).await {
        Ok(code) => code,
        Err(error) => {
            crate::bounded_stderr::write_line_within(
                format!("grapt: {error}"),
                crate::bounded_stderr::EXIT_NOTICE_BOUND,
            )
            .await;
            error.exit_class().code()
        }
    }
}

async fn terminal(arguments: &[String], host: &Host) -> u8 {
    use crate::command::terminal::{TerminalCommand, HELP};
    if arguments == ["--help"] || arguments == ["-h"] {
        println!("{HELP}");
        return 0;
    }
    let current = match std::env::current_dir() {
        Ok(current) => current,
        Err(error) => {
            eprintln!(
                "grapt: current repository is unreadable: {:?}",
                error.kind()
            );
            return 2;
        }
    };
    let user_profile = crate::command::terminal::user_profile(|name| std::env::var_os(name));
    let placeholder = |path: &std::path::Path| host.placeholder(path);
    let parsed = TerminalCommand::parse_beside(arguments, current, user_profile, &placeholder);
    let result = match parsed {
        // StateEngine starts only once the profile is trusted; see `run`.
        Ok(command) => {
            crate::client::terminal::run(command, host, || {
                let autostart = crate::stateengine_runtime::Autostart::begin();
                async move { autostart.finish().await }
            })
            .await
        }
        Err(error) => Err(crate::CommandFailure::caused_by(
            crate::ExitClass::Usage,
            error,
        )),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            crate::bounded_stderr::write_line_within(
                format!("grapt: {error}"),
                crate::bounded_stderr::EXIT_NOTICE_BOUND,
            )
            .await;
            error.exit_class().code()
        }
    }
}

/// Report a final teardown diagnostic to stderr without letting a stalled
/// terminal or full pipe hold process exit open.
pub fn report_exit_notice(line: String) {
    crate::bounded_stderr::write_line_blocking_within(
        line,
        crate::bounded_stderr::EXIT_NOTICE_BOUND,
    );
}
