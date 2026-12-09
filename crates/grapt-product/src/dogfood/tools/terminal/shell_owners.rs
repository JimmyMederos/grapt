//! Retain terminal tool outcomes through one-shot process cleanup.
use super::TerminalRegistry;
use crate::dogfood::process_control::{ShellControl, ShellRunError};
use crate::dogfood::tools::effects::ShellOutcome;
use grapt_runtime::ToolCancellation;
use grapt_types::{SessionId, ToolCallId};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::tools) enum ShellWorkFailure {
    #[error("{0}")]
    Run(String),
    #[error("{0}")]
    Input(#[from] crate::dogfood::tools::ToolInputError),
    #[cfg(windows)]
    #[error("{0}")]
    LaunchPath(#[from] crate::dogfood::tools::terminal::LaunchPathError),
    #[cfg(any(windows, target_os = "linux"))]
    #[error("sandbox helper unavailable: {0}")]
    Helper(#[source] std::io::Error),
    #[error("{0}")]
    Render(String),
    #[error("shell captured output: {0}")]
    Captured(String),
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(in crate::dogfood::tools) struct IntegrationFailure(pub String);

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
                        let output = outcome.model_output().map_err(ShellWorkFailure::Render)?;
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

impl From<String> for ShellWorkFailure {
    fn from(detail: String) -> Self {
        Self::Run(detail)
    }
}
