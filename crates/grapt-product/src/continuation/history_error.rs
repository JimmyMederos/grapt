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
    #[error("{0}")]
    Rows(#[source] Box<grapt_engine::continuation::tool_history::ToolRowsError>),
    #[error("{0}")]
    ProgressUnreadable(#[from] crate::continuation::progress::ProgressError),
    #[error("{0}")]
    AttachmentsUnreadable(#[from] crate::continuation::files::AttachmentError),
    #[error("{0}")]
    WindowUnreadable(#[from] crate::continuation::recent::WindowError),
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    ReusedCalls(#[from] grapt_engine::continuation::reused::ReusedCallsError),
    #[error("{0}")]
    OutputAssembly(#[from] grapt_engine::continuation::tool_outputs::ToolOutputAssemblyError),
    #[error("tool continuation history is unreadable: {0}")]
    UnreadablePage(#[source] grapt_session::HistoryReadError),
    #[error("{0}")]
    SharedReadFailed(#[from] BatchFault),
    #[error("permission ask is not JSON: {0}")]
    AskJson(#[source] serde_json::Error),
    #[error("permission ask is corrupt: {0}")]
    AskDecode(#[source] grapt_permission::event::PermissionEventError),
    #[error("permission reply is not JSON: {0}")]
    ReplyJson(#[source] serde_json::Error),
    #[error("permission reply is corrupt: {0}")]
    ReplyDecode(#[source] grapt_permission::event::PermissionEventError),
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

impl From<grapt_engine::continuation::tool_history::ToolRowsError> for ToolHistoryError {
    fn from(error: grapt_engine::continuation::tool_history::ToolRowsError) -> Self {
        Self::Rows(Box::new(error))
    }
}
