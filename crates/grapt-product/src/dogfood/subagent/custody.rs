//! Own spawn preparation and settlement independently of the spawning tool.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use grapt_session::subagent::{
    service as subagent_service, SubagentCancelReason, SubagentTerminal,
};
use grapt_types::{CasOutcome, ClockAuthority, SessionId, SubagentOperationId};
use tokio::sync::{oneshot, watch, Mutex};
use tokio::task::JoinSet;

use super::{ChildOptions, ServerApplication};

use crate::dogfood::execution_types::SpawnCloseError;

/// Bounds unsettled spawns and joins them after shutdown has drained the
/// prompt tasks that hold their tool-side handles.
pub(in crate::dogfood) struct SpawnCustody {
    tasks: Mutex<Option<JoinSet<Result<(), String>>>>,
    closing: watch::Sender<bool>,
}

impl SpawnCustody {
    pub(in crate::dogfood) fn new() -> Self {
        Self {
            tasks: Mutex::new(Some(JoinSet::new())),
            closing: watch::channel(false).0,
        }
    }

    async fn start(
        &self,
        work: impl std::future::Future<Output = Result<(), String>> + Send + 'static,
    ) -> Result<(), String> {
        let mut held = self.tasks.lock().await;
        let tasks = held.as_mut().ok_or("the spawn owner has shut down")?;
        while let Some(outcome) = tasks.try_join_next() {
            if let Err(error) = outcome
                .map_err(|error| error.to_string())
                .and_then(|done| done)
            {
                crate::diagnostics::report(error);
            }
        }
        if tasks.len() >= crate::dogfood::wake_custody::MAX_ACTIVE_EXECUTIONS {
            return Err(
                "spawn cleanup capacity is unavailable; retry after another spawn ends".into(),
            );
        }
        tasks.spawn(work);
        Ok(())
    }

    pub(in crate::dogfood) async fn close(&self) -> Result<(), SpawnCloseError> {
        let Some(mut tasks) = self.tasks.lock().await.take() else {
            return Ok(());
        };
        self.closing.send_replace(true);
        let mut result = Ok(());
        while let Some(outcome) = tasks.join_next().await {
            if let Err(error) = outcome
                .map_err(SpawnCloseError::Join)
                .and_then(|done| done.map_err(SpawnCloseError::Settlement))
            {
                crate::diagnostics::report(error.to_string());
                result = Err(error);
            }
        }
        result
    }
}

enum Disposition {
    HandedOff,
    Unstarted(Option<SubagentOperationId>),
    SubmissionFailed {
        operation: SubagentOperationId,
        terminal: SubagentTerminal,
        receipt: oneshot::Sender<Result<(), String>>,
    },
}

/// Signal the service-owned spawn if the tool is dropped before handoff.
pub(in crate::dogfood) struct SettleOnDrop {
    decision: Option<oneshot::Sender<Disposition>>,
    operation: Option<SubagentOperationId>,
}

impl SettleOnDrop {
    pub(in crate::dogfood) async fn begin(
        application: Arc<ServerApplication>,
        parent: SessionId,
        options: ChildOptions,
        worktree: bool,
    ) -> Result<(Self, ChildOptions), String> {
        let (prepared, placement) = oneshot::channel();
        let (decision, disposition) = oneshot::channel();
        let handle = Self {
            decision: Some(decision),
            operation: None,
        };
        let owner = &application.prompt_mailbox.spawn_custody;
        let closing = owner.closing.subscribe();
        let app = Arc::clone(&application);
        owner
            .start(async move {
                if prepared.is_closed() {
                    return Ok(());
                }
                // This service-owned future holds the destination before Git
                // starts. A dropped tool must let Git finish before removal.
                let options = if worktree {
                    options.with_worktree(&app, &parent).await
                } else {
                    Ok(options)
                };
                let options = match options {
                    Ok(options) => options,
                    Err(error) => {
                        let _ = prepared.send(Err(error));
                        return Ok(());
                    }
                };
                let removal = options.worktree_removal();
                let _ = prepared.send(Ok(options));
                finish(&app, removal, disposition.await, closing).await
            })
            .await?;
        let options = placement
            .await
            .map_err(|_| "spawn preparation owner closed")??;
        Ok((handle, options))
    }

    pub(in crate::dogfood) fn admitted(&mut self, operation: SubagentOperationId) {
        self.operation = Some(operation);
    }

    pub(in crate::dogfood) async fn fail(
        mut self,
        terminal: SubagentTerminal,
    ) -> Result<(), String> {
        let operation = self
            .operation
            .take()
            .ok_or("failed spawn has no admission")?;
        let (receipt, settled) = oneshot::channel();
        self.send(Disposition::SubmissionFailed {
            operation,
            terminal,
            receipt,
        });
        settled.await.map_err(|_| "spawn settlement owner closed")?
    }

    pub(in crate::dogfood) fn release(mut self) {
        self.send(Disposition::HandedOff);
    }

    fn send(&mut self, disposition: Disposition) {
        if let Some(decision) = self.decision.take() {
            let _ = decision.send(disposition);
        }
    }
}

impl Drop for SettleOnDrop {
    fn drop(&mut self) {
        let operation = self.operation.take();
        self.send(Disposition::Unstarted(operation));
    }
}

async fn finish(
    application: &ServerApplication,
    worktree: Option<(PathBuf, PathBuf)>,
    disposition: Result<Disposition, oneshot::error::RecvError>,
    closing: watch::Receiver<bool>,
) -> Result<(), String> {
    let (operation, terminal, receipt) = match disposition {
        Ok(Disposition::HandedOff) => return Ok(()),
        Ok(Disposition::Unstarted(operation)) => (
            operation,
            SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted),
            None,
        ),
        Ok(Disposition::SubmissionFailed {
            operation,
            terminal,
            receipt,
        }) => (Some(operation), terminal, Some(receipt)),
        Err(_) => return Err("spawn ended without returning custody to its owner".into()),
    };
    if let Some(operation) = operation {
        if !settle(application, &operation, terminal, receipt, closing).await? {
            return Ok(());
        }
    }
    if let Some((source, checkout)) = worktree {
        grapt_worktree::remove(Path::new(&source), Path::new(&checkout))
            .await
            .map_err(|error| {
                format!(
                    "unused child worktree {} was not removed: {}",
                    checkout.display(),
                    error.message()
                )
            })?;
    }
    Ok(())
}

/// Keep the operation under custody while the writer refuses settlement. The
/// final shutdown attempt can fail visibly, leaving restart to reconcile it.
async fn settle(
    application: &ServerApplication,
    operation: &SubagentOperationId,
    terminal: SubagentTerminal,
    mut receipt: Option<oneshot::Sender<Result<(), String>>>,
    mut closing: watch::Receiver<bool>,
) -> Result<bool, String> {
    let submission_failed = receipt.is_some();
    let mut reported = false;
    let mut final_attempt = false;
    loop {
        let now = application.clock.now().as_millis();
        let id = operation.clone();
        let terminal = terminal.clone();
        let outcome = application
            .control_gateway()
            .exclusive(move |inbox| {
                let store = inbox.store_mut();
                if submission_failed {
                    subagent_service::settle_failed_submission_on(store, &id, &terminal, now)
                } else {
                    subagent_service::settle_admitted_on(store, &id, &terminal, now)
                }
                .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
        match outcome {
            Ok(CasOutcome::NotLive) => {
                let error = format!(
                    "spawned child {} disappeared before settlement",
                    operation.as_str()
                );
                if let Some(receipt) = receipt.take() {
                    let _ = receipt.send(Err(error.clone()));
                }
                return Err(error);
            }
            Ok(outcome @ (CasOutcome::Applied | CasOutcome::AlreadyTerminal)) => {
                if outcome == CasOutcome::Applied {
                    application.agent_activity.send_replace(());
                }
                if let Some(receipt) = receipt.take() {
                    let _ = receipt.send(Ok(()));
                }
                return Ok(outcome == CasOutcome::Applied);
            }
            Err(cause) => {
                let error = format!(
                    "could not settle spawned child {}: {cause}",
                    operation.as_str()
                );
                if let Some(receipt) = receipt.take() {
                    let _ = receipt.send(Err(error.clone()));
                }
                if final_attempt {
                    return Err(error);
                }
                if !reported {
                    crate::diagnostics::report(error);
                    reported = true;
                }
                final_attempt = *closing.borrow();
                tokio::select! {
                    _ = closing.changed(), if !final_attempt => {}
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
        }
    }
}
