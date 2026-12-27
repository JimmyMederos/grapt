//! Late-bound tool seam connecting synchronous tool dispatch to higher-layer
//! product owners (`history`, `followup`, `subagent`, `continuation`) without cyclic edges.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use grapt_api::SealedPrincipal;
use grapt_runtime::supervisor::BoxFuture;
use grapt_runtime::ToolCancellation;
use grapt_session::inbox::InboxGateway;
use grapt_store::{artifact::FilesystemArtifactStore, EventStore};
use grapt_types::{AgentId, MessageId, SessionId, ToolCallId};

use super::ServerApplication;
use crate::background_shell::BackgroundShell;

/// Request payload for the `read_history` tool.
#[derive(Debug, Clone)]
pub(crate) enum ReadHistoryRequest {
    List {
        cursor: Option<String>,
        max_bytes: Option<usize>,
    },
    Message {
        id: MessageId,
        offset: usize,
        /// Requested chunk ceiling; `None` keeps the default chunk.
        max_bytes: Option<usize>,
        /// Active serving target for this execution, used to scope durable
        /// body-limit fallback without leaking another target's ceiling.
        active_target: Option<grapt_session::notice::CalibrationTarget>,
        /// Live body limit learned by the active serving target during
        /// this execution, before durable settlement persists it.
        live_body_limit: Option<u64>,
    },
}

/// Per-Session target-scoped live body limits shared between the execution
/// that selects/learns target refusals and the tool seam serving `read_history`.
#[derive(Debug, Default)]
pub(crate) struct SessionBodyLimits {
    active_target: Option<grapt_session::notice::CalibrationTarget>,
    limits: BTreeMap<String, u64>,
}

impl SessionBodyLimits {
    pub(crate) fn select_target(
        &mut self,
        target: Option<grapt_session::notice::CalibrationTarget>,
    ) {
        self.active_target = target;
    }

    pub(crate) fn record_refusal(
        &mut self,
        target: grapt_session::notice::CalibrationTarget,
        bytes: u64,
    ) {
        let key = target.as_str().to_owned();
        self.active_target = Some(target);
        self.limits
            .entry(key)
            .and_modify(|held| *held = (*held).min(bytes))
            .or_insert(bytes);
    }

    pub(crate) fn record_acceptance(
        &mut self,
        target: &grapt_session::notice::CalibrationTarget,
        bytes: u64,
    ) {
        if self
            .limits
            .get(target.as_str())
            .is_some_and(|&refused| bytes >= refused)
        {
            self.limits.remove(target.as_str());
        }
    }

    pub(crate) fn active(
        &self,
    ) -> (
        Option<grapt_session::notice::CalibrationTarget>,
        Option<u64>,
    ) {
        let target = self.active_target.clone();
        let limit = target
            .as_ref()
            .and_then(|target| self.limits.get(target.as_str()).copied());
        (target, limit)
    }
}

/// Live (not yet settled) target-keyed body limits by Session.
pub(crate) type LiveBodyLimits = Arc<Mutex<BTreeMap<SessionId, SessionBodyLimits>>>;

/// Request payload for the `history` tool snapshot read.
#[derive(Debug, Clone)]
pub(crate) struct HistorySnapshotRequest {
    pub(crate) session: SessionId,
    pub(crate) call: Option<ToolCallId>,
    pub(crate) artifact: Option<grapt_types::ArtifactId>,
    pub(crate) cursor: Option<u64>,
    pub(crate) offset: Option<u64>,
    pub(crate) limit: Option<usize>,
}

/// Validated arguments for spawning a background child agent.
#[derive(Debug, Clone)]
pub(crate) struct SpawnAgentTask {
    pub(crate) task_name: String,
    pub(crate) message: String,
    pub(crate) worktree: bool,
    /// The parent turns to inherit; `None` starts from the task alone.
    pub(crate) fork_turns: Option<grapt_session::ForkTurns>,
    pub(crate) agent_type: Option<AgentId>,
}

/// One foreground helper's task, and the variables the workspace that asked for
/// it reads its keys from: whatever the helper reports is masked of their values.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SubagentTask<'a> {
    pub(crate) text: &'a str,
    pub(crate) credential_environment: &'a [String],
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
        credential_environment: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<u8>, ToolPortError>>;

    fn delegate_subagent<'a>(
        &'a self,
        parent: &'a SessionId,
        agent: &'a AgentId,
        principal: &'a SealedPrincipal,
        call: &'a ToolCallId,
        task: SubagentTask<'a>,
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

    /// Whether `session` is woken when a command it left running ends. A
    /// helper agent is not: its answer is delivered when its turn ends, so
    /// nobody would read a later one.
    fn wakes_for_shells<'a>(&'a self, session: &'a SessionId) -> BoxFuture<'a, bool>;

    /// Watch a command its call left running, and wake its Session once it
    /// ends. A refusal stops the command.
    fn park_shell(&self, shell: BackgroundShell) -> Result<(), ToolPortError>;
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
    body_limits: LiveBodyLimits,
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

    /// The shared live body-limit registry for this seam.
    pub(crate) fn live_body_limits(&self) -> LiveBodyLimits {
        Arc::clone(&self.body_limits)
    }

    /// The active serving target and its live body limit for `session` in
    /// this execution, if any. Never returns another target's ceiling.
    pub(crate) fn active_body_limit(
        &self,
        session: &SessionId,
    ) -> (
        Option<grapt_session::notice::CalibrationTarget>,
        Option<u64>,
    ) {
        self.body_limits
            .lock()
            .ok()
            .and_then(|limits| limits.get(session).map(SessionBodyLimits::active))
            .unwrap_or((None, None))
    }
}

impl std::fmt::Debug for ChildSeam {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildSeam")
            .field("bound", &self.inner.get().is_some())
            .finish()
    }
}
