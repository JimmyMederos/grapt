//! Why a tool's durable history could not be projected, each fault keeping
//! the error its owner returned.
use grapt_types::ToolCallId;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ToolHistoryError {
    #[error("tool {0} has no durable ToolCalled content")]
    MissingCall(ToolCallId),
    #[error("tool {0} has duplicate durable ToolCalled content")]
    DuplicateCall(ToolCallId),
    #[error("tool {0} has duplicate durable terminal outputs")]
    DuplicateTerminal(ToolCallId),
    #[error("tool identity does not precede its own assistant call")]
    IdentityOutOfOrder,
    #[error("tool identity conflicts with its permission action")]
    IdentityPermissionConflict,
    #[error("{0}")]
    OutputTooLarge(#[source] grapt_provider::CodexToolTextTooLarge),
    #[error("{0}")]
    ProgressUnreadable(#[from] crate::continuation::progress::ProgressError),
    #[error("{0}")]
    AttachmentsUnreadable(#[from] crate::continuation::files::AttachmentError),
    #[error("{0}")]
    WindowUnreadable(#[from] crate::continuation::recent::WindowError),
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    ArtifactUnreadable(#[from] crate::continuation::artifact_reads::ArtifactReadError),
    #[error("{0}")]
    PreviewTooLarge(#[from] crate::continuation::shell_preview::ShellPreviewError),
    #[error("reused tool call identities are unreadable: {0}")]
    ReusedIdentities(#[source] grapt_session::HistoryReadError),
    #[error("tool continuation history is unreadable: {0}")]
    UnreadablePage(#[source] grapt_session::HistoryReadError),
    #[error("{0}")]
    SharedReadFailed(#[from] BatchFault),
    #[error("CodeMode cause read bound invalid")]
    InvalidCodeModeReadBudget,
    #[error("{label} artifact read bound is zero")]
    ZeroArtifactBudget { label: String },
    #[error("tool output artifact is not UTF-8")]
    InvalidOutputUtf8(#[source] std::str::Utf8Error),
    #[error("permission ask is not JSON: {0}")]
    AskJson(#[source] serde_json::Error),
    #[error("permission ask is corrupt: {0}")]
    AskDecode(#[source] grapt_permission::event::PermissionEventError),
    #[error("permission reply is not JSON: {0}")]
    ReplyJson(#[source] serde_json::Error),
    #[error("permission reply is corrupt: {0}")]
    ReplyDecode(#[source] grapt_permission::event::PermissionEventError),
    #[error("tool identity is not JSON: {0}")]
    IdentityJson(#[source] serde_json::Error),
    #[error("{0}")]
    IdentityDecode(#[source] grapt_store::event::session_tool_identity::IdentityError),
    #[error("tool execution input is unreadable: {0}")]
    UnreadableExecutionInput(#[source] grapt_session::inbox::InboxError),
    #[error("permission source messageID is invalid")]
    InvalidSourceMessage(#[source] grapt_types::IdError),
    #[error("permission.asked.2 was not decoded")]
    UndecodedAsk,
    #[error("tool identity belongs to another Session")]
    ForeignIdentity,
    #[error("duplicate recorded tool identity")]
    DuplicateIdentity,
    #[error("recorded tool name is invalid")]
    InvalidToolName,
    #[error("tool identities exceed the history row bound")]
    IdentityRowBound,
    #[error("duplicate recorded tool identity across versions")]
    DuplicateVersionedIdentity,
    #[error("permission source is not an object")]
    SourceNotObject,
    #[error("permission source type is absent")]
    MissingSourceType,
    #[error("tool permission source has unknown or missing fields")]
    InvalidSourceFields,
    #[error("permission source messageID is absent")]
    MissingSourceMessage,
    #[error("permission source callID is absent")]
    MissingSourceCall,
    #[error("permission source callID is invalid")]
    InvalidSourceCall,
    #[error("selected tool-call page is absent")]
    MissingCallPage,
    #[error("selected permission page is absent")]
    MissingPermissionPage,
    #[error("selected identity page is absent")]
    MissingIdentityPage,
    #[error("selected hosted identity page is absent")]
    MissingHostedPage,
    #[error("selected output page is absent")]
    MissingOutputPage,
    #[error("tool {0} has duplicate permission asks")]
    DuplicateAsk(ToolCallId),
    #[error("tool {call} has unusable durable action {action:?}")]
    InvalidAction { call: ToolCallId, action: String },
}

/// A tool-history fault inside a recent window is a window refusal that is
/// never a capacity one, so a later start is not tried.
impl From<ToolHistoryError> for crate::continuation::recent::WindowError {
    fn from(error: ToolHistoryError) -> Self {
        Self::Tool(Box::new(error))
    }
}

#[cfg(test)]
impl From<ToolHistoryError> for String {
    fn from(error: ToolHistoryError) -> Self {
        error.to_string()
    }
}

/// The first fault of a shared render-batch read, reported to every target
/// of the group instead of reading again.
#[derive(Debug, Clone)]
pub(crate) enum BatchFault {
    Page(Arc<grapt_session::HistoryReadError>),
    Query(Arc<grapt_store::session_event_queries::SessionQueryError>),
    ReusedIdentities(Arc<ToolHistoryError>),
}

impl std::fmt::Display for BatchFault {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Page(error) => write!(
                formatter,
                "tool continuation history is unreadable: {error}"
            ),
            Self::Query(error) => error.fmt(formatter),
            Self::ReusedIdentities(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for BatchFault {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Page(error) => Some(error.as_ref()),
            Self::Query(error) => Some(error.as_ref()),
            Self::ReusedIdentities(error) => Some(error.as_ref()),
        }
    }
}
