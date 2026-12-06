//! Settle a spawned child that never reached its prompt owner.

use std::path::PathBuf;
use std::sync::Arc;

use grapt_subagent::{SubagentCancelReason, SubagentService, SubagentTerminal};
use grapt_types::{CasOutcome, ClockAuthority, SubagentOperationId};

use super::{ChildOptions, ServerApplication};

/// Owns a spawn from its prepared worktree until the prompt driver claims the
/// child. Dropped before that claim (the spawning tool cancelled or failed),
/// it settles the still-admitted operation `Cancelled(Interrupted)` and
/// removes the checkout no child will run in. An admitted operation nobody
/// settles stays active forever, which keeps the parent from resuming.
///
/// The cancellation is the same writer-ordered compare-and-set an interrupt
/// uses, so it never races the driver: an operation it already claimed is
/// running, belongs to the driver, and keeps its checkout.
pub(in crate::dogfood) struct SettleOnDrop {
    application: Arc<ServerApplication>,
    /// An admitted child not yet handed to its prompt owner.
    operation: Option<SubagentOperationId>,
    /// The checkout's source and root, until a child owns it.
    worktree: Option<(PathBuf, PathBuf)>,
}

impl SettleOnDrop {
    pub(in crate::dogfood) fn new(
        application: Arc<ServerApplication>,
        options: &ChildOptions,
    ) -> Self {
        Self {
            application,
            operation: None,
            worktree: options.worktree_removal(),
        }
    }

    pub(in crate::dogfood) fn admitted(&mut self, operation: SubagentOperationId) {
        self.operation = Some(operation);
    }

    /// The child could not start: record `terminal`. Its checkout is removed
    /// on drop, as no child will run in it.
    pub(in crate::dogfood) fn fail(&mut self, terminal: &SubagentTerminal) -> Result<(), String> {
        match self.operation.take() {
            Some(operation) => super::settle(&self.application, &operation, terminal),
            None => Ok(()),
        }
    }

    /// The prompt driver owns the child, and the child its checkout.
    pub(in crate::dogfood) fn release(mut self) {
        self.operation = None;
        self.worktree = None;
    }
}

impl Drop for SettleOnDrop {
    fn drop(&mut self) {
        let unowned = match self.operation.take() {
            Some(operation) => match cancel_unstarted(&self.application, &operation) {
                Ok(cancelled) => cancelled,
                Err(error) => {
                    crate::diagnostics::report(format!(
                        "spawned child {} could not be settled after its spawn ended: {error}",
                        operation.as_str()
                    ));
                    false
                }
            },
            None => true,
        };
        if let Some((source, checkout)) = self.worktree.take().filter(|_| unowned) {
            remove_checkout(source, checkout);
        }
    }
}

/// Settle `operation` when it is still admitted; `false` when its prompt owner
/// already claimed it.
fn cancel_unstarted(
    application: &ServerApplication,
    operation: &SubagentOperationId,
) -> Result<bool, String> {
    let now = application.clock.now().as_millis();
    let generation = application.runtime_generation;
    let operation = operation.clone();
    let cancelled = application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            let started = SubagentService::start_on(inbox.store_mut(), &operation, generation, now)
                .map_err(|error| error.to_string())?;
            if started != CasOutcome::Applied {
                return Ok(false);
            }
            match SubagentService::settle_on(
                inbox.store_mut(),
                &operation,
                &SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted),
                now,
            )
            .map_err(|error| error.to_string())?
            {
                CasOutcome::Applied => Ok(true),
                CasOutcome::AlreadyTerminal | CasOutcome::NotLive => {
                    Err("the started child could not be settled".to_owned())
                }
            }
        })
        .map_err(|error| error.to_string())??;
    if cancelled {
        application.agent_activity.send_replace(());
    }
    Ok(cancelled)
}

/// Removal runs Git, so it is handed to the runtime; it refuses anything but
/// a clean checkout, never forcing.
fn remove_checkout(source: PathBuf, checkout: PathBuf) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        crate::diagnostics::report(format!(
            "unused child worktree {} was not removed: no runtime is left to run Git",
            checkout.display()
        ));
        return;
    };
    runtime.spawn(async move {
        if let Err(error) = grapt_worktree::remove(&source, &checkout).await {
            crate::diagnostics::report(format!(
                "unused child worktree {} was not removed: {}",
                checkout.display(),
                error.message()
            ));
        }
    });
}
