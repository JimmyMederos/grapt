//! Background terminals belong to the existing service-owned prompt future.

use std::sync::Arc;

use grapt_api::DogfoodEventHub;
use grapt_session::inbox::InboxGateway;
use grapt_session::subagent::{
    service as subagent_service, OperationStatus, SubagentCancelReason, SubagentMode,
    SubagentTerminal,
};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::{ExecutionId, RuntimeGeneration, SessionId, SubagentOperationId};
use tokio::sync::watch;

use crate::backend_result::ExecutionFailure;
use crate::execution_types::SpawnSettlementWriteError;
use crate::subagent_lifecycle::{self, ChildOutcome};

#[derive(Debug, thiserror::Error)]
pub(crate) enum BackgroundChildError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Store(#[from] grapt_session::subagent::SubagentError),
    #[error("the background child has no running admission owned by this runtime")]
    NotOwnedByRuntime,
}

pub(crate) type RenderAssistantFn = Arc<
    dyn Fn(&SessionId, &grapt_session::AssistantMessage) -> Result<String, ChildOutcome>
        + Send
        + Sync,
>;

/// Masks private values in text that is recorded for the parent to read.
pub(crate) type MaskFn = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// Narrow durable-store and notification handles needed to settle one
/// background subagent without holding a `ServerApplication` cycle.
pub(crate) struct BackgroundHost {
    pub(crate) gateway: InboxGateway,
    pub(crate) clock: Arc<SystemClock>,
    pub(crate) ids: Arc<OsRandomIds>,
    pub(crate) hub: Arc<DogfoodEventHub>,
    pub(crate) agent_activity: watch::Sender<()>,
    pub(crate) runtime_generation: RuntimeGeneration,
    pub(crate) artifacts: FilesystemArtifactStore,
    pub(crate) render_assistant: RenderAssistantFn,
    pub(crate) mask: MaskFn,
}

pub(crate) struct BackgroundChild {
    host: BackgroundHost,
    operation: SubagentOperationId,
    child: SessionId,
    admitted_seq: u64,
    execution: Option<ExecutionId>,
    wake_cancellation: Option<watch::Receiver<bool>>,
    cancellation: watch::Receiver<bool>,
    armed: bool,
}

impl BackgroundChild {
    pub(crate) fn for_prompt(
        host: BackgroundHost,
        child: &SessionId,
        admitted_seq: u64,
        cancellation: watch::Receiver<bool>,
    ) -> Result<Option<Self>, BackgroundChildError> {
        let target = child.clone();
        let context = host.gateway.exclusive_blocking(move |inbox| {
            subagent_service::child_context_on(inbox.store(), &target)
        })??;
        let Some(context) = context.filter(|context| context.mode == SubagentMode::Background)
        else {
            return Ok(None);
        };
        if !matches!(context.status, OperationStatus::Running(generation) if generation == host.runtime_generation)
        {
            return Err(BackgroundChildError::NotOwnedByRuntime);
        }
        Ok(Some(Self {
            host,
            operation: context.operation,
            child: child.clone(),
            admitted_seq,
            execution: None,
            wake_cancellation: None,
            cancellation,
            armed: true,
        }))
    }

    pub(crate) fn for_execution(
        host: BackgroundHost,
        child: &SessionId,
        admitted_seq: u64,
        execution: &ExecutionId,
        cancellation: watch::Receiver<bool>,
    ) -> Result<Option<Self>, BackgroundChildError> {
        let mut owner = Self::for_prompt(host, child, admitted_seq, cancellation)?;
        if let Some(owner) = &mut owner {
            owner.execution = Some(execution.clone());
        }
        Ok(owner)
    }

    /// The atomic claim already validated this new background run. Construct
    /// its drop owner before the next await can abandon the claimed operation.
    pub(crate) fn for_followup(
        host: BackgroundHost,
        run: &grapt_session::subagent::FollowupRun,
        cancellation: watch::Receiver<bool>,
        wake_cancellation: watch::Receiver<bool>,
    ) -> Self {
        Self {
            host,
            operation: run.operation.clone(),
            child: run.child.clone(),
            admitted_seq: run.admitted_seq,
            execution: Some(run.execution.clone()),
            wake_cancellation: Some(wake_cancellation),
            cancellation,
            armed: true,
        }
    }

    fn was_cancelled(&self) -> bool {
        *self.cancellation.borrow()
            || self
                .wake_cancellation
                .as_ref()
                .is_some_and(|cancelled| *cancelled.borrow())
    }

    pub(crate) fn finish(
        &mut self,
        execution: &Result<(), ExecutionFailure>,
    ) -> Result<(), SpawnSettlementWriteError> {
        let render = Arc::clone(&self.host.render_assistant);
        let outcome = match &self.execution {
            Some(execution) => subagent_lifecycle::child_output_for_execution(
                &self.host.gateway,
                &self.host.clock,
                &self.host.ids,
                &self.child,
                execution,
                |child, candidate| render(child, candidate),
            ),
            None => subagent_lifecycle::child_output(
                &self.host.gateway,
                &self.host.clock,
                &self.host.ids,
                &self.child,
                self.admitted_seq,
                SubagentMode::Background,
                |child, candidate| render(child, candidate),
            ),
        };
        let artifacts = self.host.artifacts.for_session(&self.child);
        // A reason can quote the provider, and is read by the parent.
        let failed = |reason: &str| SubagentTerminal::Failed {
            error: (self.host.mask)(reason),
        };
        let terminal = match (execution, outcome) {
            (Ok(()), Ok(answer)) => subagent_lifecycle::completed(&artifacts, &self.child, &answer)
                .unwrap_or_else(|error| failed(&error.to_string())),
            (_, Err(ChildOutcome::Cancelled(_) | ChildOutcome::Budget(_))) => {
                SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted)
            }
            (Err(ExecutionFailure::Published(error)), _) => failed(&error.to_string()),
            _ if self.was_cancelled() => {
                SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted)
            }
            (Err(ExecutionFailure::Unpublished(error)), _) => failed(&error.to_string()),
            (Ok(()), Err(outcome)) => failed(outcome.reason()),
        };
        subagent_lifecycle::settle(
            &self.host.gateway,
            &self.host.clock,
            &self.host.agent_activity,
            &self.operation,
            &terminal,
        )?;
        self.host.agent_activity.send_replace(());
        self.armed = false;
        Ok(())
    }
}

impl Drop for BackgroundChild {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let terminal = if self.was_cancelled() {
            SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted)
        } else {
            SubagentTerminal::Failed {
                error: "the owned background execution was abandoned".into(),
            }
        };
        if let Err(error) = subagent_lifecycle::settle(
            &self.host.gateway,
            &self.host.clock,
            &self.host.agent_activity,
            &self.operation,
            &terminal,
        ) {
            self.host.hub.invalidate_session_because(
                &self.child,
                &format!(
                    "session {}: background settlement failed: {error}",
                    self.child
                ),
            );
        }
        self.host.agent_activity.send_replace(());
    }
}
