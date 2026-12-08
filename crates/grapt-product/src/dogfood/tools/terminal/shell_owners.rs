//! Retain terminal tool outcomes through one-shot process cleanup.
use super::super::effects::ShellOutcome;
use super::TerminalRegistry;
use crate::dogfood::process_control::ShellControl;
use grapt_runtime::ToolCancellation;
use grapt_types::{SessionId, ToolCallId};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ShellWorkFailure(String);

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
    ) -> Result<ShellOutcome, String>
    where
        F: FnOnce(ShellControl) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<ShellOutcome, String>> + Send + 'static,
    {
        self.shells
            .run(
                session,
                Some(call),
                observed_ms,
                Some(cancellation),
                move |control| async move {
                    let cleanup = control.cleanup.clone();
                    let outcome = work(control).await.map_err(ShellWorkFailure)?;
                    if cleanup.result().is_err() {
                        let output = outcome.model_output().map_err(ShellWorkFailure)?;
                        return Err(ShellWorkFailure(format!(
                            "shell captured output: {}",
                            String::from_utf8_lossy(&output)
                        )));
                    }
                    Ok(outcome)
                },
            )
            .await
            .map_err(|error| error.to_string())
    }

    pub(in crate::dogfood) async fn run_helper_owned<T, F, Fut>(
        &self,
        session: SessionId,
        work: F,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(ShellControl) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, String>> + Send + 'static,
    {
        self.shells
            .run_helper_owned(session, move |control| async move {
                work(control).await.map_err(ShellWorkFailure)
            })
            .await
            .map_err(|error| error.to_string())
    }
}
