//! Late-bound tool seam connecting synchronous tool dispatch to higher-layer
//! product owners (`history`, `followup`, `subagent`, `continuation`) without cyclic edges.

use std::sync::{Arc, OnceLock, Weak};

use grapt_api::SealedPrincipal;
use grapt_runtime::supervisor::BoxFuture;
use grapt_runtime::ToolCancellation;
use grapt_session::inbox::InboxGateway;
use grapt_store::{artifact::FilesystemArtifactStore, EventStore};
use grapt_types::{AgentId, MessageId, SessionId, ToolCallId};

use super::ServerApplication;

/// Request payload for the `read_history` tool.
#[derive(Debug, Clone)]
pub(crate) enum ReadHistoryRequest {
    List { cursor: Option<String> },
    Message { id: MessageId, offset: usize },
}

/// Request payload for the `history` tool snapshot read.
#[derive(Debug, Clone)]
pub(crate) struct HistorySnapshotRequest {
    pub(crate) session: SessionId,
    pub(crate) call: Option<ToolCallId>,
    pub(crate) cursor: Option<u64>,
    pub(crate) offset: Option<u64>,
}

/// Validated arguments for spawning a background child agent.
#[derive(Debug, Clone)]
pub(crate) struct SpawnAgentTask {
    pub(crate) task_name: String,
    pub(crate) message: String,
    pub(crate) worktree: bool,
    pub(crate) fork_history: bool,
    pub(crate) agent_type: Option<AgentId>,
}

/// Failure crossing the late-bound tool seam for history and subagent tools.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ToolPortError {
    #[error("the application is gone; the requested operation is unavailable")]
    ApplicationGone,
    #[error("{0}")]
    Failed(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Failure crossing the late-bound tool seam for `followup_task`, preserving
/// the refusal vs unconfirmed outcome distinction.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FollowupToolError {
    #[error("the child execution seam was never bound")]
    Unbound,
    #[error("the application is gone; followup task is unavailable")]
    ApplicationGone,
    #[error("{0}")]
    Refused(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    Unconfirmed(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Higher-layer tool operations bound once during `assembly` after
/// `ServerApplication` is placed in its `Arc`.
pub(crate) trait ProductToolPort: Send + Sync {
    fn read_history(
        &self,
        session: &SessionId,
        request: ReadHistoryRequest,
    ) -> Result<Vec<u8>, ToolPortError>;

    fn submit_followup(
        &self,
        sender: &SessionId,
        target: &SessionId,
        principal: &SealedPrincipal,
        call: &ToolCallId,
        text: &str,
    ) -> Result<Vec<u8>, FollowupToolError>;

    fn spawn_agent<'a>(
        &'a self,
        parent: &'a SessionId,
        agent: &'a AgentId,
        principal: &'a SealedPrincipal,
        call: &'a ToolCallId,
        task: &'a SpawnAgentTask,
    ) -> BoxFuture<'a, Result<Vec<u8>, ToolPortError>>;

    fn delegate_subagent<'a>(
        &'a self,
        parent: &'a SessionId,
        agent: &'a AgentId,
        principal: &'a SealedPrincipal,
        call: &'a ToolCallId,
        task: &'a str,
        cancellation: &'a ToolCancellation,
    ) -> BoxFuture<'a, Result<Vec<u8>, ToolPortError>>;

    fn interrupt_agent(
        &self,
        parent: &SessionId,
        child: &SessionId,
    ) -> Result<Vec<u8>, ToolPortError>;

    fn progress_owner(
        &self,
        store: &EventStore,
        session: &SessionId,
        call: &ToolCallId,
    ) -> Option<(ToolCallId, MessageId)>;

    fn history_snapshot<'a>(
        &'a self,
        gateway: &'a InboxGateway,
        artifacts: Arc<FilesystemArtifactStore>,
        request: HistorySnapshotRequest,
    ) -> BoxFuture<'a, Result<Vec<u8>, ToolPortError>>;
}

struct BoundSeam {
    application: Weak<ServerApplication>,
    port: Option<Arc<dyn ProductToolPort>>,
}

/// The late-bound route from the synchronous tool seam back to the execution
/// owner. Holds a `Weak<ServerApplication>` so the executor never keeps the
/// application alive in a reference cycle.
#[derive(Clone, Default)]
pub(crate) struct ChildSeam {
    inner: Arc<OnceLock<BoundSeam>>,
}

impl ChildSeam {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn bind(
        &self,
        application: Weak<ServerApplication>,
        port: Arc<dyn ProductToolPort>,
    ) -> Result<(), ()> {
        self.inner
            .set(BoundSeam {
                application,
                port: Some(port),
            })
            .map_err(|_| ())
    }

    #[cfg(test)]
    pub(crate) fn bind_application(&self, application: Weak<ServerApplication>) -> Result<(), ()> {
        self.inner
            .set(BoundSeam {
                application,
                port: None,
            })
            .map_err(|_| ())
    }

    pub(crate) fn get(&self) -> Option<&Weak<ServerApplication>> {
        self.inner.get().map(|bound| &bound.application)
    }

    pub(crate) fn port(&self) -> Option<&Arc<dyn ProductToolPort>> {
        self.inner.get().and_then(|bound| bound.port.as_ref())
    }
}

impl std::fmt::Debug for ChildSeam {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildSeam")
            .field("bound", &self.inner.get().is_some())
            .finish()
    }
}
