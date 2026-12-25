//! One-shot shell runs owned through process cleanup: how a run fails, and
//! the owned run that retains its outcome when cleanup is unconfirmed.
use super::{ShellOutcome, ShellRenderError, ShellWaitError};
use crate::background_shell::ShellExit;
use crate::process_control::{Attended, Patience, ShellCleanupError, ShellControl, ShellRunError};
use crate::tools::terminal::TerminalRegistry;
use grapt_runtime::ToolCancellation;
use grapt_types::{SessionId, ToolCallId};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum ShellWorkFailure {
    #[error("shell cancelled before launch; no command ran")]
    CancelledBeforeLaunch,
    #[error("shell argv changed after authorization")]
    ArgvChanged,
    #[cfg(not(any(windows, target_os = "linux")))]
    #[error("{}", crate::tools::sandbox::unsupported_platform_refusal())]
    SandboxUnsupported,
    #[cfg(target_os = "linux")]
    #[error("{0}")]
    PrepareSandbox(#[from] crate::tools::sandbox::posix::PrepareError),
    #[cfg(target_os = "linux")]
    #[error("{0}")]
    SandboxCommandLine(#[from] crate::tools::sandbox::posix::CommandLineError),
    #[cfg(windows)]
    #[error("{0}")]
    PrepareWindowsSandbox(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[cfg(any(windows, target_os = "linux"))]
    #[error("{0}")]
    StartSandbox(#[from] crate::tools::sandbox::StartFailure),
    #[cfg(any(windows, target_os = "linux"))]
    #[error("shell cancelled during sandbox startup")]
    CancelledDuringStartup,
    #[cfg(target_os = "linux")]
    #[error("sandbox helper has no PID")]
    HelperPidAbsent,
    #[error("shell {0} was absent")]
    PipeAbsent(&'static str),
    #[cfg(not(windows))]
    #[error("shell spawn failed: {source}{}", cleanup_suffix(.cleanup.as_deref()))]
    Spawn {
        #[source]
        source: processkit::Error,
        cleanup: Option<Arc<ShellCleanupError>>,
    },
    #[cfg(not(windows))]
    #[error("shell spawn failed: {cause}; {0}", cause = cleanup_cause(.0))]
    UncontainedSpawn(#[source] Arc<ShellCleanupError>),
    #[cfg(windows)]
    #[error("{0}")]
    WindowsSpawn(#[source] crate::tools::terminal::spawn_failure::SpawnFailure),
    #[cfg(windows)]
    #[error("shell workdir unavailable: {0}")]
    Workdir(#[source] std::io::Error),
    #[cfg(windows)]
    #[error("shell pipe duplication failed: {0}")]
    PipeDuplication(#[source] filedescriptor::Error),
    #[cfg(windows)]
    #[error("shell {pipe} registration failed: {source}")]
    PipeRegistration {
        pipe: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[cfg(any(windows, target_os = "linux"))]
    #[error("{}", crate::tools::sandbox::failure(.enforcement, &.source.to_string(), Some(true)))]
    SandboxRun {
        enforcement: grapt_types::RealizedEnforcement,
        #[source]
        source: Box<Self>,
    },
    #[error("{}", setup_failure(.work.as_deref(), .cleanup))]
    SetupCleanup {
        work: Option<Box<Self>>,
        #[source]
        cleanup: Arc<ShellCleanupError>,
    },
    #[error("shell wait failed: {0}")]
    Wait(#[source] ShellWaitError),
    #[error("shell output read failed: {}", cleanup_cause(.0))]
    OutputRead(#[source] Arc<ShellCleanupError>),
    #[error(
        "shell timed out after {timeout_ms} ms; captured output: {stdout}\n[stderr]\n{stderr}"
    )]
    TimedOut {
        timeout_ms: u64,
        /// The end of stdout, then what supervision has to say.
        stdout: String,
        stderr: String,
        /// Both streams at length.
        output: String,
        notices: Vec<String>,
        #[source]
        cleanup: Option<Arc<ShellCleanupError>>,
    },
    #[error("shell cancelled; {0}")]
    Cancelled(#[source] Box<Self>),
    #[error(
        "shell cancelled; root exit observed after termination was requested; captured output: {0}"
    )]
    CancelledAfterExit(String),
    #[error("{0}")]
    Input(#[from] crate::tools::ToolInputError),
    #[cfg(windows)]
    #[error("{0}")]
    LaunchPath(#[from] crate::tools::terminal::LaunchPathError),
    #[cfg(any(windows, target_os = "linux"))]
    #[error("sandbox helper unavailable: {0}")]
    Helper(#[source] std::io::Error),
    #[error("{0}")]
    Render(#[from] ShellRenderError),
    /// It ended, but its cleanup is unconfirmed.
    #[error("shell captured output: {output}")]
    Captured {
        exit: ShellExit,
        notices: Vec<String>,
        /// Both streams at length, then the notices and the exit.
        output: String,
    },
}

impl ShellWorkFailure {
    /// What supervision has to say of a command stopped for running too long,
    /// and what it had printed.
    pub(in crate::tools) fn timed_out(&self) -> Option<(&[String], &str)> {
        match self {
            Self::TimedOut {
                output, notices, ..
            } => Some((notices, output)),
            #[cfg(any(windows, target_os = "linux"))]
            Self::SandboxRun { source, .. } => source.timed_out(),
            _ => None,
        }
    }

    /// What stands for `outcome` while its cleanup is unconfirmed.
    pub(super) fn unconfirmed(outcome: ShellOutcome) -> Self {
        let (exit, notices) = (outcome.exit(), outcome.notices.clone());
        match outcome.model_output() {
            Ok(output) => Self::Captured {
                exit,
                notices,
                output: String::from_utf8_lossy(&output).into_owned(),
            },
            Err(error) => error.into(),
        }
    }

    /// How a command whose cleanup is unconfirmed ended, what supervision has
    /// to say of it, and its output.
    pub(in crate::tools) fn captured(&self) -> Option<(&ShellExit, &[String], &str)> {
        match self {
            Self::Captured {
                exit,
                notices,
                output,
            } => Some((exit, notices, output)),
            #[cfg(any(windows, target_os = "linux"))]
            Self::SandboxRun { source, .. } => source.captured(),
            _ => None,
        }
    }

    /// Whether someone stopped the command.
    pub(in crate::tools) fn stopped(&self) -> bool {
        match self {
            Self::CancelledBeforeLaunch | Self::Cancelled(_) | Self::CancelledAfterExit(_) => true,
            #[cfg(any(windows, target_os = "linux"))]
            Self::CancelledDuringStartup => true,
            #[cfg(any(windows, target_os = "linux"))]
            Self::SandboxRun { source, .. } => source.stopped(),
            Self::SetupCleanup { work, .. } => work.as_deref().is_some_and(Self::stopped),
            _ => false,
        }
    }

    /// What a command that ran out of time had printed on stderr.
    pub(super) fn timed_out_stderr(&mut self) -> Option<&mut String> {
        match self {
            Self::TimedOut { stderr, .. } => Some(stderr),
            #[cfg(any(windows, target_os = "linux"))]
            Self::SandboxRun { source, .. } => source.timed_out_stderr(),
            _ => None,
        }
    }
}

#[cfg(windows)]
impl ShellWorkFailure {
    pub(in crate::tools) fn prepare_windows_sandbox(
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::PrepareWindowsSandbox(Box::new(error))
    }
}

pub(in crate::tools) fn cleanup_suffix(cleanup: Option<&ShellCleanupError>) -> String {
    cleanup.map_or_else(String::new, |error| {
        format!("; shell cleanup unconfirmed: {error}")
    })
}

fn setup_failure(work: Option<&ShellWorkFailure>, cleanup: &ShellCleanupError) -> String {
    let reason = work.map_or_else(|| "shell setup failed".into(), ToString::to_string);
    #[cfg(target_os = "linux")]
    return crate::tools::sandbox::posix::failed_cleanup(&reason, &cleanup.to_string());
    #[cfg(not(target_os = "linux"))]
    return format!("{reason}{}", cleanup_suffix(Some(cleanup)));
}

/// Show the native error when the caller already provides the operation label.
pub(in crate::tools) fn cleanup_cause(error: &ShellCleanupError) -> &dyn std::fmt::Display {
    match std::error::Error::source(error) {
        Some(source) => source,
        None => error,
    }
}

pub(in crate::tools) async fn run_shell_owned<F, Fut>(
    registry: &TerminalRegistry,
    session: SessionId,
    call: ToolCallId,
    observed_ms: Option<u64>,
    cancellation: ToolCancellation,
    work: F,
) -> Result<ShellOutcome, ShellRunError<ShellWorkFailure>>
where
    F: FnOnce(ShellControl) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<ShellOutcome, ShellWorkFailure>> + Send + 'static,
{
    registry
        .shell_owners()
        .run(
            session,
            Some(call),
            observed_ms,
            Some(cancellation),
            move |control| confirmed(control, work),
        )
        .await
}

/// [`run_shell_owned`] for a command that may go on without its call: at
/// once with [`Patience::None`], else when `over` resolves. `no_place` is to
/// end one that may not go on.
pub(in crate::tools) async fn run_shell_detachable<F, Fut>(
    registry: &TerminalRegistry,
    call: (SessionId, ToolCallId, Option<u64>),
    cancellation: ToolCancellation,
    patience: Patience,
    (over, no_place): (impl std::future::Future<Output = ()>, impl FnOnce()),
    work: F,
) -> Result<Attended<ShellOutcome, ShellWorkFailure>, ShellRunError<ShellWorkFailure>>
where
    F: FnOnce(ShellControl) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<ShellOutcome, ShellWorkFailure>> + Send + 'static,
{
    registry
        .shell_owners()
        .run_detachable(
            call,
            cancellation,
            patience,
            (over, no_place),
            move |control| confirmed(control, work),
        )
        .await
}

/// The outcome of `work`, or its output alone while cleanup is unconfirmed.
async fn confirmed<F, Fut>(control: ShellControl, work: F) -> Result<ShellOutcome, ShellWorkFailure>
where
    F: FnOnce(ShellControl) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<ShellOutcome, ShellWorkFailure>> + Send + 'static,
{
    let cleanup = control.cleanup.clone();
    let outcome = work(control).await?;
    match cleanup.result() {
        Ok(()) => Ok(outcome),
        Err(_) => Err(ShellWorkFailure::unconfirmed(outcome)),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use crate::tools::terminal::TerminalRegistry;
    use crate::tools::{effects::integration, mcp_call::EffectFailure};
    #[tokio::test]
    async fn integration_spawn_retains_processkit_failure_through_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::error::Error;
        let scratch = tempfile::tempdir()?;
        let session = "ses_integration_spawn_failure".parse()?;
        let missing = scratch.path().join("missing-command");
        let program = missing.to_str().ok_or("test path is not UTF-8")?.to_owned();
        let registry = TerminalRegistry::default();
        let failure = registry
            .run_helper_owned(session, move |control| {
                integration::run(scratch.path().to_owned(), vec![program], control)
            })
            .await
            .map_err(EffectFailure::caused_by)
            .err()
            .ok_or("missing command launched")?;
        assert!(failure.to_string().contains("shell spawn failed:"));
        let cause = std::iter::successors(Some(&failure as &(dyn Error + 'static)), |&error| {
            error.source()
        })
        .find_map(|error| error.downcast_ref::<processkit::Error>())
        .ok_or("terminal owner lost the processkit failure")?;
        assert!(
            matches!(
                cause.reason(),
                processkit::ErrorReason::Spawn { source, .. }
                    if source.kind() == std::io::ErrorKind::NotFound
            ),
            "{cause:?}"
        );
        Ok(())
    }
}
