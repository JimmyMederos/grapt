// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: URL consent through existing durable global form ownership.
//! A live MCP wait owns a durable form, its Session's or its folder's;
//! reopening never owns the wait.
mod ownership;
mod progress;
use super::sink::McpEventSink;
use crate::host::{RequestError, RequestFuture};
use grapt_session::inbox::{InboxGateway, LentInbox};
use grapt_store::form::{catalog::FormState, global::GlobalFormBinding, FormService};
use grapt_store::{AggregateId, OsRandomIds, SystemClock};
use grapt_types::{
    ClockAuthority, EventId, FormId, FormSuspensionReason, IdAuthority, LocationRef,
    McpElicitationId, SessionId,
};
use ownership::Owner;
use serde_json::{json, Value};
use std::sync::Arc;

#[cfg(test)]
#[path = "elicitation_tests.rs"]
mod tests;

/// Whether a form's metadata says an MCP server asked for it. Only the Session
/// that owns such a form may see it, unlike the Session's other questions.
pub fn is_elicitation(info: &Value) -> bool {
    matches!(
        info["metadata"]["kind"].as_str(),
        Some(FORM_KIND | URL_FORM_KIND)
    )
}

const FORM_KIND: &str = "mcp-elicitation";
const URL_FORM_KIND: &str = "mcp-url-elicitation";

#[derive(Debug, thiserror::Error)]
pub enum RecoveryError {
    #[error("{0}")]
    GlobalCatalog(#[source] grapt_store::form::FormError),
    #[error("{0}")]
    GlobalSettlement(#[source] GlobalFormSettlementError),
}

#[derive(Debug, thiserror::Error)]
pub enum GlobalFormSettlementError {
    #[error("{0}")]
    Writer(#[source] grapt_store::WriteError),
    #[error("recovery event identity")]
    EventId(#[source] grapt_types::IdError),
    #[error("{0}")]
    Suspend(#[source] grapt_store::form::FormError),
}

impl GlobalFormSettlementError {
    fn is_storage_failure(&self) -> bool {
        match self {
            Self::Writer(error) => error.is_storage_failure(),
            Self::EventId(_) => false,
            Self::Suspend(error) => error.is_storage_failure(),
        }
    }
}

/// Settle what a lost process left open. Each form that cannot be read or
/// suspended is skipped and returned as a warning; a database failure still
/// fails recovery.
pub fn recover(
    store: &mut grapt_store::EventStore,
    ids: &dyn IdAuthority,
    clock: &dyn ClockAuthority,
) -> Result<Vec<String>, RecoveryError> {
    let (records, skipped) =
        grapt_store::form::global_catalog::pending_global_forms_for_recovery(store)
            .map_err(RecoveryError::GlobalCatalog)?;
    let mut warnings: Vec<_> = skipped.iter().map(ToString::to_string).collect();
    for record in records {
        if let Err(error) = suspend_lost(store, ids, clock, &record) {
            if error.is_storage_failure() {
                return Err(RecoveryError::GlobalSettlement(error));
            }
            warnings.push(format!("global form {}: {error}", record.id));
        }
    }
    Ok(warnings)
}

fn suspend_lost(
    store: &mut grapt_store::EventStore,
    ids: &dyn IdAuthority,
    clock: &dyn ClockAuthority,
    record: &grapt_store::form::global_catalog::GlobalFormRecord,
) -> Result<(), GlobalFormSettlementError> {
    store
        .elect_writer(&AggregateId::Form(record.id.clone()))
        .map_err(GlobalFormSettlementError::Writer)?;
    if record.state == FormState::Pending {
        let event: EventId = format!("evt_{}", ids.mint().as_str())
            .parse()
            .map_err(GlobalFormSettlementError::EventId)?;
        FormService::suspend_on(
            store,
            &event,
            &record.id,
            FormSuspensionReason::ProcessLoss,
            clock.now().as_millis(),
        )
        .map_err(GlobalFormSettlementError::Suspend)?;
    }
    Ok(())
}

/// The durable global forms MCP elicitations raise. A host that also raises
/// forms of its own keeps its concrete sink `E`; MCP itself uses the erased
/// producer.
#[derive(Debug)]
pub struct FormProducer<E: ?Sized = dyn McpEventSink> {
    pub gateway: InboxGateway,
    pub ids: Arc<OsRandomIds>,
    pub clock: Arc<SystemClock>,
    /// Delivery of form and progress events, and the owning Session's
    /// lifecycle hooks when a form waits on a person.
    pub events: Arc<E>,
}

impl<E: ?Sized> Clone for FormProducer<E> {
    fn clone(&self) -> Self {
        Self {
            gateway: self.gateway.clone(),
            ids: Arc::clone(&self.ids),
            clock: Arc::clone(&self.clock),
            events: Arc::clone(&self.events),
        }
    }
}

impl<E: McpEventSink + 'static> FormProducer<E> {
    /// The same producer, delivering through its sink as MCP sees it.
    pub fn erased(&self) -> FormProducer {
        FormProducer {
            gateway: self.gateway.clone(),
            ids: Arc::clone(&self.ids),
            clock: Arc::clone(&self.clock),
            events: Arc::clone(&self.events) as Arc<dyn McpEventSink>,
        }
    }
}

/// Why a live form connection could not be opened for one server.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("{0}")]
    Location(#[source] grapt_types::LocationRefError),
    #[error("elicitation connection identity")]
    Identity,
}

fn with_form_writer<R, F>(gateway: &InboxGateway, work: F) -> Result<R, RequestError>
where
    F: FnOnce(&mut LentInbox<'_>) -> Result<R, RequestError> + Send + 'static,
    R: Send + 'static,
{
    // The gateway's blocking wait already hands a multi-thread worker's
    // other tasks to another thread before it parks.
    gateway.exclusive_blocking(work)?
}

impl FormProducer {
    fn event(&self) -> Result<EventId, RequestError> {
        format!("evt_{}", self.ids.mint().as_str())
            .parse()
            .map_err(RequestError::EventId)
    }

    pub fn connect(&self, location: &str, server: &str) -> Result<LiveForms, ConnectError> {
        Ok(LiveForms {
            producer: self.clone(),
            location: LocationRef::new(location, None).map_err(ConnectError::Location)?,
            session: None,
            server: server.into(),
            // This token is local to one admitted call on one held connection.
            // It is never reconstructed from a server name or reused after process loss.
            connection: McpElicitationId::new(self.ids.mint().as_str())
                .ok_or(ConnectError::Identity)?,
            pending: None,
            form_mode: true,
            url_mode: true,
            startup: false,
            progress: None,
        })
    }

    pub(crate) fn connect_startup(
        &self,
        place: super::Place<'_>,
    ) -> Result<LiveForms, ConnectError> {
        let mut forms = self
            .connect(place.directory, place.server)?
            .for_connection(place.key);
        forms.startup = true;
        Ok(forms)
    }
}

pub struct LiveForms {
    producer: FormProducer,
    location: LocationRef,
    /// The only Session whose clients may answer, when the connection is its.
    session: Option<SessionId>,
    server: String,
    connection: McpElicitationId,
    pending: Option<(FormId, Owner)>,
    form_mode: bool,
    url_mode: bool,
    startup: bool,
    progress: Option<Arc<progress::LiveProgress>>,
}

impl std::fmt::Debug for LiveForms {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveForms")
            .field("server", &self.server)
            .field("location", &self.location)
            .field("pending", &self.pending)
            .finish_non_exhaustive()
    }
}

impl LiveForms {
    /// Ask for the connection held under `key`: one a Session has to itself
    /// asks only that Session's clients, and a folder's asks the folder's.
    pub fn for_connection(mut self, key: &str) -> Self {
        self.session = super::session_scope::owning_session(key);
        self
    }

    pub fn observe_progress(
        &mut self,
        session: &grapt_types::SessionId,
        message: &grapt_types::MessageId,
        call: &grapt_types::ToolCallId,
        source_call: &grapt_types::ToolCallId,
        tool: &str,
    ) {
        self.progress = Some(Arc::new(progress::LiveProgress::new(
            self.producer.clone(),
            self.connection.as_str().into(),
            session.clone(),
            message.clone(),
            call.clone(),
            source_call.clone(),
            tool.into(),
        )));
    }
}

impl crate::runtime::channel::ServerRequestHandler for LiveForms {
    fn protocol(&mut self, revision: &str) {
        self.form_mode = matches!(revision, "2025-06-18" | "2025-11-25");
        self.url_mode = revision == "2025-11-25";
    }

    fn progress(&self) -> Option<Arc<dyn crate::runtime::channel::ProgressObserver>> {
        self.progress
            .clone()
            .map(|progress| progress as Arc<dyn crate::runtime::channel::ProgressObserver>)
    }

    fn cancelled(&mut self) -> Result<(), RequestError> {
        self.suspend()
    }
    fn answer<'a>(
        &'a mut self,
        request: &'a crate::incoming::ServerRequest,
        dispatch: Option<&'a grapt_store::form::global::CallDispatch>,
    ) -> RequestFuture<'a> {
        Box::pin(async move {
            if request.params()["mode"] == "url" {
                if !self.url_mode {
                    return Err(RequestError::UrlNotNegotiated);
                }
                let url = crate::elicitation::UrlElicitation::parse(request.params())?;
                return match self.present_url(&url, dispatch).await? {
                    Some(answer) => url.response(&answer).map_err(RequestError::Url),
                    None => Ok(json!({"action":"cancel"})),
                };
            }
            if !self.form_mode {
                return Err(RequestError::FormNotNegotiated);
            }
            let mut fields = crate::elicitation::form_fields(request.params())?;
            let message = request.params()["message"]
                .as_str()
                .filter(|text| text.len() <= 4096)
                .ok_or(RequestError::MessageBound)?;
            // An empty form still requires an explicit decision.
            let confirm_only = fields.as_array().is_some_and(Vec::is_empty);
            if !self.has_recipient()? {
                return if confirm_only {
                    Ok(json!({"action":"decline"}))
                } else {
                    Err(RequestError::NoRecipient)
                };
            }
            if confirm_only {
                fields = confirmation_fields();
            }
            let metadata = json!({"kind":FORM_KIND,"server":self.server,"message":message});
            let answer = self.present_form(metadata, fields, dispatch).await?;
            match answer {
                Some(answer) if confirm_only => confirmation_response(&answer),
                Some(answer) => Ok(json!({"action":"accept","content":answer})),
                None => Ok(json!({"action":"cancel"})),
            }
        })
    }

    fn require_urls<'a>(
        &'a mut self,
        requirements: &'a crate::elicitation::UrlRequirements,
        dispatch: Option<&'a grapt_store::form::global::CallDispatch>,
    ) -> crate::host::UrlRequirementsFuture<'a> {
        Box::pin(async move {
            use crate::elicitation::{ElicitationError, UrlElicitationOutcome as Outcome};
            if !self.url_mode {
                return Err(RequestError::UrlNotNegotiated);
            }
            for url in requirements.requests() {
                let Some(answer) = self.present_url(url, dispatch).await? else {
                    return Ok(Outcome::Cancelled);
                };
                let response = url.response(&answer).map_err(RequestError::Url)?;
                match response["action"].as_str() {
                    Some("accept") => {}
                    Some("decline") => return Ok(Outcome::Declined),
                    _ => return Err(RequestError::Url(ElicitationError::InvalidDecision)),
                }
            }
            Ok(Outcome::Accepted)
        })
    }
}

/// The single explicit decision asked for an elicitation whose schema has no
/// properties: the server still learns nothing unless the user accepts.
fn confirmation_fields() -> Value {
    json!([{"key":"decision","type":"string","title":"Allow this request",
        "required":true,"custom":false,"options":[
            {"value":"accept","label":"Accept"},
            {"value":"decline","label":"Decline"}]}])
}

fn confirmation_response(answer: &Value) -> Result<Value, RequestError> {
    match answer["decision"].as_str() {
        Some("accept") => Ok(json!({"action":"accept","content":{}})),
        Some("decline") => Ok(json!({"action":"decline"})),
        _ => Err(RequestError::ConfirmDecision),
    }
}

impl Drop for LiveForms {
    fn drop(&mut self) {
        // Best effort during a dropped future only. Normal call exits use the
        // explicit fallible settlement path; process loss is recovered at startup.
        if let Err(error) = self.suspend() {
            grapt_tools::diagnostics::report(format!("global form suspension failed: {error}"));
        }
    }
}

impl LiveForms {
    async fn present_url(
        &mut self,
        url: &crate::elicitation::UrlElicitation,
        dispatch: Option<&grapt_store::form::global::CallDispatch>,
    ) -> Result<Option<Value>, RequestError> {
        if !self.url_mode {
            return Err(RequestError::UrlNotNegotiated);
        }
        if !self.has_recipient()? {
            return Err(RequestError::NoRecipient);
        }
        let metadata = json!({"kind":URL_FORM_KIND,"server":self.server,
            "message":url.message(),"url":url.url(),"host":url.host(),
            // This is the SERVER's ID, never our local owner/correlation.
            "elicitationId":url.id().as_str()});
        self.present_form(metadata, url.fields(), dispatch).await
    }

    async fn present_form(
        &mut self,
        mut metadata: Value,
        fields: Value,
        dispatch: Option<&grapt_store::form::global::CallDispatch>,
    ) -> Result<Option<Value>, RequestError> {
        let id: FormId = format!("frm_{}", self.producer.ids.mint().as_str())
            .parse()
            .map_err(RequestError::FormId)?;
        let owner = match self.session.clone() {
            Some(session) => Owner::Session(session),
            None => Owner::Location(Box::new(GlobalFormBinding {
                elicitation: McpElicitationId::new(self.producer.ids.mint().as_str())
                    .ok_or(RequestError::ElicitationId)?,
                connection: self.connection.clone(),
                location: self.location.clone(),
                // Observational, and ABSENT rather than invented when no call
                // frames this request. It records which dispatch raised the
                // form; it does not own it. Ownership stays
                // `FormOwner::Global(elicitation)` and the form's own sessionID
                // stays the literal "global" below.
                call: dispatch.cloned(),
            })),
        };
        if self.startup {
            metadata["startup"] = json!(true);
        }
        let session = self.session.as_ref().map_or("global", |id| id.as_str());
        let info = json!({"id":id.as_str(),"sessionID":session,"title":format!("{} is requesting input",self.server),
            "metadata":metadata,"fields":fields});
        self.publish_form(&id, &owner, info)?;
        // This form already exists for an in-flight call; a
        // notifier cannot answer it or replay that MCP effect.
        self.producer.events.waiting_for_input().await;
        self.settle_answer(&id, &owner).await
    }

    fn publish_form(
        &mut self,
        id: &FormId,
        owner: &Owner,
        info: Value,
    ) -> Result<(), RequestError> {
        let event = self.producer.event()?;
        let form = id.clone();
        let creating = owner.clone();
        let events = Arc::clone(&self.producer.events);
        let created_ms = self.producer.clock.now().as_millis();
        // Keep creation and installation of the drop guard in the same
        // poll so cancelling the future cannot orphan a committed form.
        with_form_writer(&self.producer.gateway, move |inbox| {
            creating.create(inbox.store_mut(), &event, &form, &info, created_ms)?;
            events.form_changed(inbox, creating.session(), &form, &event);
            Ok(())
        })?;
        self.pending = Some((id.clone(), owner.clone()));
        Ok(())
    }

    async fn settle_answer(
        &mut self,
        id: &FormId,
        owner: &Owner,
    ) -> Result<Option<Value>, RequestError> {
        match self.wait_for_settlement(id, owner).await {
            Ok(answer) => {
                self.pending = None;
                Ok(answer)
            }
            Err(error) => {
                let suspension = self.suspend();
                match suspension {
                    Ok(()) => Err(error),
                    Err(suspension) => Err(RequestError::Settlement {
                        answer: Box::new(error),
                        suspension: Box::new(suspension),
                    }),
                }
            }
        }
    }

    async fn wait_for_settlement(
        &self,
        id: &FormId,
        owner: &Owner,
    ) -> Result<Option<Value>, RequestError> {
        loop {
            let form = id.clone();
            let owner = owner.clone();
            let gateway = self.producer.gateway.clone();
            let state = tokio::task::spawn_blocking(move || {
                with_form_writer(&gateway, move |inbox| owner.state(inbox.store(), &form))
            })
            .await
            .map_err(RequestError::WriterTask)??;
            match state {
                FormState::Answered(answer) => return Ok(Some(answer)),
                FormState::Cancelled => return Ok(None),
                FormState::Suspended(_) => return Err(RequestError::OwnerLost),
                FormState::Pending => {}
            }
            // The admitted form is durable. Its channel owns the wait bound
            // while authenticated renderers may disconnect and reconnect.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    fn has_recipient(&self) -> Result<bool, RequestError> {
        self.producer
            .events
            .has_form_recipient(&self.location, self.session.as_ref())
            .map_err(|_| RequestError::RecipientRegistry)
    }

    /// Settle a form nobody waits for any more, if one is still open.
    pub fn suspend(&mut self) -> Result<(), RequestError> {
        let Some((id, owner)) = self.pending.clone() else {
            return Ok(());
        };
        let event = self.producer.event()?;
        let events = Arc::clone(&self.producer.events);
        let created_ms = self.producer.clock.now().as_millis();
        with_form_writer(&self.producer.gateway, move |inbox| {
            let applied = owner.lose(inbox.store_mut(), &event, &id, created_ms)?;
            if applied == grapt_types::CasOutcome::Applied {
                events.form_changed(inbox, owner.session(), &id, &event);
            }
            Ok(())
        })?;
        self.pending = None;
        Ok(())
    }
}
