//! Request, reply, and error types for the permission HTTP boundary.
use crate::service::{PermissionError, PermissionProjectionError};
use grapt_store::log::LogError;
use grapt_types::{
    AgentId, AuthenticatedClientId, CasOutcome, DecisionNonce, EventId, PermissionId,
    PermissionReply, PermissionSuspensionReason, ProjectId, RequestId, SessionId,
};
use serde_json::Value;

/// One effect a tool call would have, checked and shown on its own.
#[derive(Debug, Clone)]
pub struct PermissionConsequence {
    pub action: String,
    pub resource: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionHttpSource {
    Tool { message_id: String, call_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionHttpLifecycle {
    Pending,
    Suspended(PermissionSuspensionReason),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PermissionHttpRequest {
    pub id: PermissionId,
    pub session: SessionId,
    pub agent: AgentId,
    pub action: String,
    pub resources: Vec<String>,
    pub save: Option<Vec<String>>,
    pub metadata: Option<Value>,
    pub source: Option<PermissionHttpSource>,
    pub lifecycle: PermissionHttpLifecycle,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PermissionHttpPage {
    pub requests: Vec<PermissionHttpRequest>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionHttpReply {
    Once,
    Session,
    Always,
    Reject,
}

impl PermissionHttpReply {
    pub(super) fn canonical(self) -> PermissionReply {
        match self {
            Self::Once => PermissionReply::Once,
            Self::Session => PermissionReply::Session,
            Self::Always => PermissionReply::Always,
            Self::Reject => PermissionReply::Reject,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PermissionOwner<'a> {
    pub subject: &'a str,
    pub client: &'a AuthenticatedClientId,
}

#[derive(Debug, Clone)]
pub struct DecisionIds {
    pub event: EventId,
    pub request: RequestId,
    pub nonce: DecisionNonce,
}

#[derive(Debug, Clone)]
pub struct PermissionReplyCommand<'a> {
    pub owner: PermissionOwner<'a>,
    pub session: &'a SessionId,
    pub id: &'a PermissionId,
    pub reply: PermissionHttpReply,
    pub project: Option<&'a ProjectId>,
    pub created_ms: i64,
    pub decision: DecisionIds,
}

#[derive(Debug)]
pub struct PermissionReplyEffect {
    pub(super) outcome: CasOutcome,
    pub(super) committed: Option<crate::tool_authority::CommittedPermissionReply>,
}

impl PermissionReplyEffect {
    pub fn outcome(&self) -> CasOutcome {
        self.outcome
    }

    pub fn take_committed(&mut self) -> Option<crate::tool_authority::CommittedPermissionReply> {
        self.committed.take()
    }
}

impl PartialEq<CasOutcome> for PermissionReplyEffect {
    fn eq(&self, other: &CasOutcome) -> bool {
        self.outcome == *other
    }
}

impl PartialEq<PermissionReplyEffect> for CasOutcome {
    fn eq(&self, other: &PermissionReplyEffect) -> bool {
        *self == other.outcome
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PermissionHttpError {
    #[error("approval unavailable (headless): no matching approver is attached; no effect ran")]
    ApprovalUnavailable,
    #[error(transparent)]
    Domain(#[from] PermissionError),
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Store(crate::service::PermissionWriteError),
    #[error("permission {0} was not found")]
    NotFound(PermissionId),
    #[error("permission {0} belongs to another authority principal")]
    WrongPrincipal(PermissionId),
    #[error("permission {0} belongs to another authenticated client")]
    WrongClient(PermissionId),
    #[error("permission {id} is not live ({reason:?})")]
    NotLive {
        id: PermissionId,
        reason: PermissionSuspensionReason,
    },
    #[error("permission session approval bound {max} is exhausted")]
    ApprovalBound { max: usize },
    #[error("permission resource bound {max} is exceeded")]
    ResourceBound { max: usize },
    /// One more open request would no longer fit the session's complete
    /// snapshot, so the ask is refused before anything is recorded.
    #[error(
        "session {session} already has {max} open permission requests; answer or cancel one \
         before asking again"
    )]
    PendingBound { session: SessionId, max: usize },
    #[error("permission {0} is already in use; choose a new permission id")]
    RequestConflict(PermissionId),
    #[error("permission decision identity could not be minted: {0}")]
    Identity(String),
    #[error("an always permission reply requires a project")]
    ProjectRequired,
    #[error("permission {id}: adjunct record corrupt: {reason}")]
    Corruption { id: PermissionId, reason: String },
    #[error("permission event replay refused: {0}")]
    Replay(String),
    #[error("permission event replay refused: {0}")]
    ReplayLog(#[source] LogError),
    #[error("permission event replay refused: {0}")]
    Projection(#[source] PermissionProjectionError),
    #[error(transparent)]
    ToolAuthority(#[from] crate::tool_authority::ToolAuthorizationError),
    #[error("{action} is denied by the {layer} permission policy")]
    Denied { action: String, layer: &'static str },
}

impl From<grapt_store::WriteError> for PermissionHttpError {
    fn from(error: grapt_store::WriteError) -> Self {
        Self::Store(error.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedPermissionRule {
    pub project: ProjectId,
    pub action: String,
    pub resource: String,
}
