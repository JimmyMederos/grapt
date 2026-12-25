//! Exact-argv integration commands share the session-owned shell supervisors.
use super::*;
use std::process::ExitStatus;

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum IntegrationError {
    #[error("integration command cancelled before launch; no command ran")]
    Cancelled,
    #[error("integration command argv is empty")]
    EmptyArgv,
    #[cfg(not(windows))]
    #[error("integration command containment unavailable: {0}")]
    Containment(#[source] processkit::Error),
    #[cfg(windows)]
    #[error("SystemRoot is unavailable for the integration command adapter")]
    MissingSystemRoot,
    #[error("integration command output length overflowed")]
    OutputLength(#[source] std::num::TryFromIntError),
    #[error("integration command credential exceeded the output bound")]
    OutputBound,
    #[error("{0}")]
    Shell(#[from] ShellWorkFailure),
    #[error("{0}")]
    Render(#[from] ShellRenderError),
    #[error("integration command exited with {status}{}; captured output: {output}", cleanup_detail(.cleanup.as_deref()))]
    Exit {
        status: ExitStatus,
        output: String,
        #[source]
        cleanup: Option<Arc<ShellCleanupError>>,
    },
}

fn cleanup_detail(cleanup: Option<&ShellCleanupError>) -> String {
    cleanup.map_or_else(String::new, |error| {
        format!("; cleanup unconfirmed: {error}")
    })
}

pub(in crate::tools) async fn run(
    root: PathBuf,
    argv: Vec<String>,
    control: ShellControl,
) -> Result<Vec<u8>, IntegrationError> {
    const TIMEOUT_MS: u64 = 10 * 60 * 1_000;
    if control.cancellation.cancelled_by().is_some() {
        return Err(IntegrationError::Cancelled);
    }
    let (program, arguments) = argv.split_first().ok_or(IntegrationError::EmptyArgv)?;
    #[cfg(not(windows))]
    let outcome = {
        let mut command = tokio::process::Command::new(program);
        command
            .args(arguments)
            .current_dir(root)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let group = processkit::ProcessGroup::new().map_err(IntegrationError::Containment)?;
        unix_shell::supervise_prepared(
            command,
            TIMEOUT_MS,
            Ok(group),
            (&[], None),
            None,
            #[cfg(target_os = "linux")]
            None,
            Some(control),
        )
        .await?
    };
    #[cfg(windows)]
    let outcome = {
        let mut command = windows_spawn::Command::new(program);
        command.args(arguments).current_dir(root).env_clear();
        let system_root =
            std::env::var_os("SystemRoot").ok_or(IntegrationError::MissingSystemRoot)?;
        command.env("SystemRoot", system_root);
        windows_shell::supervise_prepared(command, None, TIMEOUT_MS, (&[], None), Some(control))
            .await?
    };
    if outcome.status.success() && outcome.cleanup.is_ok() {
        if outcome.out.observed
            > u64::try_from(outcome.out.bytes.len()).map_err(IntegrationError::OutputLength)?
        {
            return Err(IntegrationError::OutputBound);
        }
        Ok(outcome.out.bytes)
    } else {
        let status = outcome.status;
        let cleanup = outcome.cleanup.clone().err();
        let output = outcome.model_output()?;
        Err(IntegrationError::Exit {
            status,
            output: String::from_utf8_lossy(&output).into_owned(),
            cleanup,
        })
    }
}
