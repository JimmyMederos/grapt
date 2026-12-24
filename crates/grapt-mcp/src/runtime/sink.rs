//! The host's side of MCP live events. An MCP server's catalog changes, the
//! forms its elicitations open and settle, and its call progress all
//! reach clients through the host's event hub; a form that waits on a person
//! also tells that Session's lifecycle hooks. This crate decides when each
//! happens; the host owns how it is delivered.
use grapt_session::inbox::LentInbox;
use grapt_types::{EventId, FormId, LocationRef, MessageId, SessionId, ToolCallId};
use std::future::Future;
use std::pin::Pin;

/// A server's tool catalog, or one of its resources, changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogChange {
    pub event: EventId,
    pub created_ms: i64,
    /// A digest of the registry key, never the location itself.
    pub scope: String,
    pub resource: bool,
}

/// Where one MCP call's display-only progress stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressStatus {
    Running,
    Completed,
}

/// One throttled progress update for an active MCP call.
#[derive(Debug, Clone, Copy)]
pub struct ToolProgress<'a> {
    pub event: &'a EventId,
    pub created_ms: i64,
    pub session: &'a SessionId,
    pub message: &'a MessageId,
    pub call: &'a ToolCallId,
    pub source_call: &'a ToolCallId,
    pub tool: &'a str,
    pub text: &'a str,
    pub status: ProgressStatus,
}

/// The host could not say whether anyone can answer a form.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("form recipients are unavailable")]
pub struct RecipientsUnavailable;

/// Delivery of MCP live events. Delivery is advisory: a failure never changes
/// a call's result, so the host reports it rather than returning it.
pub trait McpEventSink: Send + Sync + std::fmt::Debug {
    fn catalog_changed(&self, change: CatalogChange);
    fn tool_progress(&self, progress: ToolProgress<'_>);
    /// A form was created or settled by `event`, on the writer that committed
    /// it: the Session `owner`'s, or a global one.
    fn form_changed(
        &self,
        inbox: &LentInbox<'_>,
        owner: Option<&SessionId>,
        form: &FormId,
        event: &EventId,
    );
    /// Whether a client is attached that can answer a form at `location`, and
    /// that shows the Session `owner` when it is that Session's form.
    fn has_form_recipient(
        &self,
        location: &LocationRef,
        owner: Option<&SessionId>,
    ) -> Result<bool, RecipientsUnavailable>;
    /// A form now waits on a person; the owning Session's hooks hear it.
    fn waiting_for_input(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

#[cfg(test)]
#[path = "sink_recording.rs"]
pub(crate) mod recording;
