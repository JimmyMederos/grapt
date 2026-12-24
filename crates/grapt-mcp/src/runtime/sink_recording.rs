//! A sink that records what MCP delivered, and whose recipient presence a test
//! sets, in place of the host's event hub and attached approvers.
use super::{CatalogChange, McpEventSink, ProgressStatus, RecipientsUnavailable, ToolProgress};
use grapt_session::inbox::LentInbox;
use grapt_types::{EventId, FormId, LocationRef, MessageId, SessionId, ToolCallId};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// One delivered progress update, owned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Progress {
    pub(crate) session: SessionId,
    pub(crate) message: MessageId,
    pub(crate) call: ToolCallId,
    pub(crate) source_call: ToolCallId,
    pub(crate) tool: String,
    pub(crate) text: String,
    pub(crate) status: ProgressStatus,
}

#[derive(Debug, Default)]
pub(crate) struct RecordingSink {
    recipients: AtomicBool,
    pub(crate) catalogs: Mutex<Vec<CatalogChange>>,
    pub(crate) progress: Mutex<Vec<Progress>>,
    pub(crate) forms: Mutex<Vec<(FormId, EventId)>>,
    pub(crate) waits: AtomicUsize,
}

impl RecordingSink {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Whether an approver is attached to answer global forms.
    pub(crate) fn attach(&self, present: bool) {
        self.recipients.store(present, Ordering::SeqCst);
    }

    pub(crate) fn progress(&self) -> Vec<Progress> {
        self.progress
            .lock()
            .map(|held| held.clone())
            .unwrap_or_default()
    }
}

impl McpEventSink for RecordingSink {
    fn catalog_changed(&self, change: CatalogChange) {
        if let Ok(mut held) = self.catalogs.lock() {
            held.push(change);
        }
    }

    fn tool_progress(&self, progress: ToolProgress<'_>) {
        if let Ok(mut held) = self.progress.lock() {
            held.push(Progress {
                session: progress.session.clone(),
                message: progress.message.clone(),
                call: progress.call.clone(),
                source_call: progress.source_call.clone(),
                tool: progress.tool.to_owned(),
                text: progress.text.to_owned(),
                status: progress.status,
            });
        }
    }

    fn form_changed(
        &self,
        _inbox: &LentInbox<'_>,
        _owner: Option<&SessionId>,
        form: &FormId,
        event: &EventId,
    ) {
        if let Ok(mut held) = self.forms.lock() {
            held.push((form.clone(), event.clone()));
        }
    }

    fn has_form_recipient(
        &self,
        _location: &LocationRef,
        _owner: Option<&SessionId>,
    ) -> Result<bool, RecipientsUnavailable> {
        Ok(self.recipients.load(Ordering::SeqCst))
    }

    fn waiting_for_input(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.waits.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}
