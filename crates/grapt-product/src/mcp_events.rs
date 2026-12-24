//! MCP live events delivered through the product's event hub: catalog change
//! hints, form publication, call progress and recipient presence. A
//! Session-owned producer also tells that Session's lifecycle hooks when one
//! of its forms waits on a person.
use grapt_api::wire::{
    BoundedString, DogfoodEvent, FiniteF64, LiveEvent, McpCatalogChangedData, ToolProgressData,
    ToolProgressEntry, ToolProgressMetadata, ToolProgressStatus, WireId,
};
use grapt_api::DogfoodEventHub;
use grapt_extensions::mcp::sink::{
    CatalogChange, McpEventSink, ProgressStatus, RecipientsUnavailable, ToolProgress,
};
use grapt_session::inbox::LentInbox;
use grapt_types::{EventId, FormId, LocationRef, SessionId};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub(crate) type WaitingFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
pub(crate) type WaitingHook = Arc<dyn Fn() -> WaitingFuture + Send + Sync>;

pub(crate) struct HubEvents {
    hub: Arc<DogfoodEventHub>,
    on_waiting: Option<WaitingHook>,
}

impl std::fmt::Debug for HubEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubEvents")
            .field("has_waiting_hook", &self.on_waiting.is_some())
            .finish_non_exhaustive()
    }
}

impl HubEvents {
    /// Location-wide delivery, such as server startup, with no Session hook
    /// owner.
    pub(crate) fn location(hub: Arc<DogfoodEventHub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            on_waiting: None,
        })
    }

    /// The hub a host-owned form, such as a question, also publishes through.
    pub(crate) fn hub(&self) -> &Arc<DogfoodEventHub> {
        &self.hub
    }

    /// Delivery for one Session's calls; its waiting callback hears form waits.
    pub(crate) fn with_waiting_hook(
        hub: Arc<DogfoodEventHub>,
        on_waiting: Option<WaitingHook>,
    ) -> Arc<Self> {
        Arc::new(Self { hub, on_waiting })
    }
}

fn catalog_event(change: CatalogChange) -> Option<DogfoodEvent> {
    let scope = BoundedString::try_new(change.scope).ok()?;
    let id = WireId::<EventId>::parse(change.event.as_str().into())?;
    let created = FiniteF64::try_new(change.created_ms as f64).ok()?;
    let event = LiveEvent::new(id, created, McpCatalogChangedData { scope });
    Some(if change.resource {
        DogfoodEvent::McpResourceChanged(event)
    } else {
        DogfoodEvent::McpCatalogChanged(event)
    })
}

fn progress_event(progress: ToolProgress<'_>) -> Option<DogfoodEvent> {
    let status = match progress.status {
        ProgressStatus::Running => ToolProgressStatus::Running,
        ProgressStatus::Completed => ToolProgressStatus::Completed,
    };
    let entry = ToolProgressEntry::new(progress.tool, status)
        .ok()?
        .with_message(progress.text)
        .ok()?;
    let data = ToolProgressData::new(
        WireId::parse(progress.session.as_str().into())?,
        WireId::parse(progress.message.as_str().into())?,
        WireId::parse(progress.call.as_str().into())?,
        ToolProgressMetadata::new(vec![entry]).ok()?,
    )
    .with_source_call(WireId::parse(progress.source_call.as_str().into())?);
    Some(DogfoodEvent::ToolProgress(LiveEvent::new(
        WireId::<EventId>::parse(progress.event.as_str().into())?,
        FiniteF64::try_new(progress.created_ms as f64).ok()?,
        data,
    )))
}

impl McpEventSink for HubEvents {
    fn catalog_changed(&self, change: CatalogChange) {
        let Some(event) = catalog_event(change) else {
            return;
        };
        if let Err(error) = self.hub.publish(&event) {
            crate::diagnostics::report(format!("MCP catalog refresh hint unavailable: {error}"));
        }
    }

    fn tool_progress(&self, progress: ToolProgress<'_>) {
        if let Some(event) = progress_event(progress) {
            // Advisory delivery cannot change the tool's result or its ledger.
            let _ = self.hub.publish(&event);
        }
    }

    fn form_changed(
        &self,
        inbox: &LentInbox<'_>,
        owner: Option<&SessionId>,
        form: &FormId,
        event: &EventId,
    ) {
        match owner {
            Some(session) => {
                crate::application::input_events::publish_id(inbox, &self.hub, session, event);
            }
            None => crate::global_form_events::publish(inbox, &self.hub, form, event),
        }
    }

    fn has_form_recipient(
        &self,
        location: &LocationRef,
        owner: Option<&SessionId>,
    ) -> Result<bool, RecipientsUnavailable> {
        match owner {
            Some(session) => self.hub.has_session_form_recipient(location, session),
            None => self.hub.has_global_form_recipient(location),
        }
        .map_err(|_| RecipientsUnavailable)
    }

    fn waiting_for_input(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        match &self.on_waiting {
            Some(notify) => notify(),
            None => Box::pin(async {}),
        }
    }
}

#[cfg(test)]
#[path = "mcp_events_tests.rs"]
mod tests;
