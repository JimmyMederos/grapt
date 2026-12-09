//! Retain terminal tool outcomes through one-shot process cleanup.
use super::TerminalRegistry;
use crate::dogfood::process_control::{ShellCleanupError, ShellControl, ShellRunError};
use crate::dogfood::tools::effects::{ShellOutcome, ShellRenderError, ShellWaitError};
use grapt_runtime::ToolCancellation;
use grapt_types::{SessionId, ToolCallId};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::tools) enum ShellWorkFailure {
    #[error("shell cancelled before launch; no command ran")]
    CancelledBeforeLaunch,
    #[error("shell argv changed after authorization")]
    ArgvChanged,
    #[cfg(not(any(windows, target_os = "linux")))]
    #[error("{}", crate::dogfood::tools::sandbox::unsupported_platform_refusal())]
    SandboxUnsupported,
    #[cfg(target_os = "linux")]
    #[error("{0}")]
    PrepareSandbox(#[from] crate::dogfood::tools::sandbox::posix::PrepareError),
    #[cfg(target_os = "linux")]
    #[error("{0}")]
    SandboxCommandLine(#[from] crate::dogfood::tools::sandbox::posix::CommandLineError),
    #[cfg(windows)]
    #[error("{0}")]
    PrepareWindowsSandbox(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[cfg(any(windows, target_os = "linux"))]
    #[error("{0}")]
    StartSandbox(#[from] crate::dogfood::tools::sandbox::StartFailure),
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
    WindowsSpawn(#[source] super::process::SpawnFailure),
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
    #[error("{}", crate::dogfood::tools::sandbox::failure(.enforcement, &.source.to_string(), Some(true)))]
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
        "shell timed out after {timeout_ms} ms; captured output: {output}\n[stderr]\n{stderr}"
    )]
    TimedOut {
        timeout_ms: u64,
        output: String,
        stderr: String,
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
    Input(#[from] crate::dogfood::tools::ToolInputError),
    #[cfg(windows)]
    #[error("{0}")]
    LaunchPath(#[from] crate::dogfood::tools::terminal::LaunchPathError),
    #[cfg(any(windows, target_os = "linux"))]
    #[error("sandbox helper unavailable: {0}")]
    Helper(#[source] std::io::Error),
    #[error("{0}")]
    Render(#[from] ShellRenderError),
    #[error("shell captured output: {0}")]
    Captured(String),
}

#[cfg(windows)]
impl ShellWorkFailure {
    pub(in crate::dogfood::tools) fn prepare_windows_sandbox(
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::PrepareWindowsSandbox(Box::new(error))
    }
}

impl TerminalRegistry {
    pub(in crate::dogfood) fn shell_owners(
        &self,
    ) -> Arc<crate::dogfood::process_control::ShellOwners> {
        Arc::clone(&self.shells)
    }

    pub(in crate::dogfood::tools) async fn run_shell_owned<F, Fut>(
        &self,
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
        self.shells
            .run(
                session,
                Some(call),
                observed_ms,
                Some(cancellation),
                move |control| async move {
                    let cleanup = control.cleanup.clone();
                    let outcome = work(control).await?;
                    if cleanup.result().is_err() {
                        let output = outcome.model_output()?;
                        return Err(ShellWorkFailure::Captured(
                            String::from_utf8_lossy(&output).into_owned(),
                        ));
                    }
                    Ok(outcome)
                },
            )
            .await
    }

    pub(in crate::dogfood) async fn run_helper_owned<T, E, F, Fut>(
        &self,
        session: SessionId,
        work: F,
    ) -> Result<T, ShellRunError<E>>
    where
        T: Send + 'static,
        E: std::error::Error + Send + 'static,
        F: FnOnce(ShellControl) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, E>> + Send + 'static,
    {
        self.shells.run_helper_owned(session, work).await
    }
}

pub(in crate::dogfood::tools) fn cleanup_suffix(cleanup: Option<&ShellCleanupError>) -> String {
    cleanup.map_or_else(String::new, |error| {
        format!("; shell cleanup unconfirmed: {error}")
    })
}

fn setup_failure(work: Option<&ShellWorkFailure>, cleanup: &ShellCleanupError) -> String {
    let reason = work.map_or_else(|| "shell setup failed".into(), ToString::to_string);
    #[cfg(target_os = "linux")]
    return crate::dogfood::tools::sandbox::posix::failed_cleanup(&reason, &cleanup.to_string());
    #[cfg(not(target_os = "linux"))]
    return format!("{reason}{}", cleanup_suffix(Some(cleanup)));
}

/// Show the native error when the caller already provides the operation label.
pub(in crate::dogfood::tools) fn cleanup_cause(
    error: &ShellCleanupError,
) -> &dyn std::fmt::Display {
    match std::error::Error::source(error) {
        Some(source) => source,
        None => error,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::TerminalRegistry;
    use crate::dogfood::tools::{effects::integration, mcp_call::EffectFailure};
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
