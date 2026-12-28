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

use crate::execution::Execution;
use crate::host::Host;
use crate::{command_error_exit, executor, CliCommand};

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

/// Run the command, starting Tokio only if dispatch needs it.
pub fn main(invocation: Invocation, host: Host) -> ! {
    main_with_drain(invocation, host, std::convert::identity)
}

/// Drain the embedding application's remaining services outside Tokio, with
/// the runtime still alive to drive any outstanding work until process exit.
pub fn main_with_drain(invocation: Invocation, host: Host, drain: impl FnOnce(i32) -> i32) -> ! {
    let runtime;
    let code = match start(invocation, &host) {
        Execution::Ready(code) => code,
        Execution::Async(work) => {
            runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("grapt: the async runtime cannot start: {:?}", error.kind());
                    std::process::exit(2);
                }
            };
            runtime.block_on(work)
        }
    };
    // Exit without joining runtime threads: a run cancelled while its stdout
    // reader was not draining leaves one blocked in that write.
    std::process::exit(drain(code))
}

/// `invocation`'s exit status, run under `host` on the caller's runtime.
pub async fn run(invocation: Invocation, host: Host) -> i32 {
    start(invocation, &host).resolve().await
}

fn start(invocation: Invocation, host: &Host) -> Execution<'_, i32> {
    let Invocation {
        program,
        arguments: raw,
    } = invocation;
    let arguments: Vec<String> = match raw.iter().cloned().map(OsString::into_string).collect() {
        Ok(arguments) => arguments,
        Err(_) => {
            return Execution::Ready(i32::from(command_error_exit(
                &"command arguments must be valid Unicode",
            )))
        }
    };
    // Ephemeral policy is chosen before even installation preparation: that
    // normal path can write profiles, logs and registration/installation state.
    if let Some(command) = crate::command::ephemeral::parse_early(&arguments) {
        return parsed(command, host)
            .then(move |code| host.finish(i32::from(code)))
            .then(|(code, _)| Execution::Ready(code));
    }
    #[cfg(any(target_os = "linux", windows))]
    if is_bundled(program.as_deref()) {
        return Execution::deferred(async move {
            match crate::installation::bundled_stateengine(&raw).await {
                Ok(code) => code,
                Err(error) => {
                    eprintln!("se: {error}");
                    2
                }
            }
        });
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = program;
    // Standalone command help precedes installation and profile discovery.
    let help = arguments
        .split_first()
        .and_then(|(command, rest)| crate::command::help::parse(command, rest));
    if let Some(topic) = help {
        return executor::dispatch(CliCommand::FocusedHelp(topic), host)
            .then(|code| Execution::Ready(i32::from(code)));
    }
    // These commands inspect the running executable or print shell source.
    // They also work when installation preparation would refuse.
    if matches!(
        arguments.first().map(String::as_str),
        Some("doctor" | "completions")
    ) {
        return parsed(CliCommand::parse(arguments), host)
            .then(|code| Execution::Ready(i32::from(code)));
    }
    #[cfg(windows)]
    {
        if raw
            .first()
            .is_some_and(|value| value == "--installation-user-path")
        {
            return Execution::Ready(crate::installation::user_path_worker());
        }
        match crate::installation::windows_launcher() {
            Ok(Some(launcher)) => {
                return Execution::deferred(async move {
                    match launcher.redirect(&raw).await {
                        Ok(Some(code)) => code,
                        Ok(None) => installed(arguments, raw, host).resolve().await,
                        Err(error) => {
                            eprintln!("grapt: {error}");
                            2
                        }
                    }
                })
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("grapt: {error}");
                return Execution::Ready(2);
            }
        }
    }
    installed(arguments, raw, host)
}

fn installed(arguments: Vec<String>, raw: Vec<OsString>, host: &Host) -> Execution<'_, i32> {
    if arguments.first().is_some_and(|value| {
        matches!(
            value.as_str(),
            "update" | "revert" | "uninstall" | "recover-sign-in"
        )
    }) {
        return crate::installation::dispatch(&arguments).then(|result| {
            Execution::Ready(match result {
                Ok(message) => {
                    println!("{message}");
                    0
                }
                Err(error) => {
                    eprintln!("grapt: {error}");
                    2
                }
            })
        });
    }
    #[cfg(any(target_os = "linux", windows))]
    let start = match crate::installation::prepare() {
        Ok(start) => start,
        Err(error) => {
            eprintln!("grapt: {error}");
            return Execution::Ready(2);
        }
    };
    #[cfg(any(target_os = "linux", windows))]
    if let Some(binary) = start.redirect {
        return Execution::deferred(async move {
            let _guard = start.guard;
            match tokio::process::Command::new(binary)
                .args(raw)
                .status()
                .await
            {
                Ok(status) => status.code().unwrap_or(2),
                Err(error) => {
                    eprintln!("grapt: active build cannot start: {:?}", error.kind());
                    2
                }
            }
        });
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = raw;
    // The host's services stop while the guard is held.
    dispatch(arguments, host)
        .then(move |code| host.finish(i32::from(code)))
        .then(move |(code, detached)| {
            #[cfg(any(target_os = "linux", windows))]
            release(start.guard, detached);
            #[cfg(not(any(target_os = "linux", windows)))]
            let _ = detached;
            Execution::Ready(code)
        })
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
fn dispatch(arguments: Vec<String>, host: &Host) -> Execution<'_, u8> {
    match arguments.first().map(String::as_str) {
        None => terminal(&[], host),
        Some("code") => terminal(&arguments[1..], host),
        Some("tui") => match host.attached_info(&arguments[1..]) {
            Some(Ok(code)) => Execution::Ready(code),
            Some(Err(error)) => refusal(format!("grapt: {}", error.message), error.class.code()),
            None => Execution::deferred(async move { interface(&arguments[1..], host).await }),
        },
        Some("serve") => Execution::deferred(async move {
            match host.serve(&arguments[1..]).await {
                Some(code) => code,
                None => parsed(CliCommand::parse(arguments), host).resolve().await,
            }
        }),
        Some(_) => parsed(CliCommand::parse(arguments), host),
    }
}

fn parsed(command: Result<CliCommand, crate::CommandError>, host: &Host) -> Execution<'_, u8> {
    match command {
        Ok(command) => executor::dispatch(command, host),
        Err(error) => Execution::Ready(command_error_exit(&error)),
    }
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

#[cfg(any(target_os = "linux", windows))]
fn is_bundled(program: Option<&std::ffi::OsStr>) -> bool {
    program
        .and_then(|path| std::path::Path::new(path).file_name())
        .is_some_and(|name| {
            name == "se" || cfg!(windows) && name.to_string_lossy().eq_ignore_ascii_case("se.exe")
        })
}

/// The interface's own arguments, for a launcher holding a profile and
/// Session. The interface reports its own usage and refusals.
/// This interface uses a host already running. The trusted terminal launcher
/// and non-ephemeral `grapt run` own automatic StateEngine startup.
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

fn terminal<'a>(arguments: &[String], host: &'a Host) -> Execution<'a, u8> {
    use crate::command::terminal::{TerminalCommand, HELP};
    if arguments == ["--help"] || arguments == ["-h"] {
        println!("{HELP}");
        return Execution::Ready(0);
    }
    let current = match std::env::current_dir() {
        Ok(current) => current,
        Err(error) => {
            eprintln!(
                "grapt: current repository is unreadable: {:?}",
                error.kind()
            );
            return Execution::Ready(2);
        }
    };
    let user_profile = crate::command::terminal::user_profile(|name| std::env::var_os(name));
    let placeholder = |path: &std::path::Path| host.placeholder(path);
    let parsed = TerminalCommand::parse_beside(arguments, current, user_profile, &placeholder);
    let command = match parsed {
        Ok(command) => command,
        Err(error) => {
            let error = crate::CommandFailure::caused_by(crate::ExitClass::Usage, error);
            return refusal(format!("grapt: {error}"), error.exit_class().code());
        }
    };
    Execution::deferred(async move {
        // StateEngine starts only once the profile is trusted; see `run`.
        let result = crate::client::terminal::run(command, host, || {
            let autostart = crate::stateengine_runtime::Autostart::begin();
            async move { autostart.finish().await }
        })
        .await;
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
    })
}

/// A synchronous process exit can wait on the writer. An embedder running
/// on Tokio must yield while the writer drains or its timeout expires.
fn refusal(line: String, code: u8) -> Execution<'static, u8> {
    if tokio::runtime::Handle::try_current().is_ok() {
        Execution::deferred(async move {
            crate::bounded_stderr::write_line_within(
                line,
                crate::bounded_stderr::EXIT_NOTICE_BOUND,
            )
            .await;
            code
        })
    } else {
        report_exit_notice(line);
        Execution::Ready(code)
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
