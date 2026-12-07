// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: URL consent through existing durable global form ownership.
//! A live MCP wait owns a durable global form; reopening never owns the wait.
mod progress;
use grapt_api::DogfoodEventHub;
use grapt_session::inbox::InboxGateway;
use grapt_store::form::{
    catalog::FormState, global::GlobalFormBinding, global_catalog::global_form, FormService,
};
use grapt_store::{AggregateId, OsRandomIds, SystemClock};
use grapt_types::{
    ClockAuthority, EventId, FormId, FormSuspensionReason, IdAuthority, LocationRef,
    McpElicitationId,
};
use serde_json::{json, Value};
use std::sync::Arc;

#[cfg(test)]
#[path = "elicitation_tests.rs"]
mod tests;

/// Settle what a lost process left open. Each form that cannot be read or
/// suspended is skipped and returned as a warning; a database failure still
/// fails recovery.
pub(super) fn recover(
    store: &mut grapt_store::EventStore,
    ids: &dyn IdAuthority,
    clock: &dyn ClockAuthority,
) -> Result<Vec<String>, String> {
    let mut warnings = super::tools::ask::recover(store, ids, clock)?;
    let (records, skipped) =
        grapt_store::form::global_catalog::pending_global_forms_for_recovery(store)
            .map_err(|error| error.to_string())?;
    warnings.extend(skipped.iter().map(ToString::to_string));
    for record in records {
        match suspend_lost(store, ids, clock, &record) {
            Ok(()) => {}
            Err(Unsettled::Storage(reason)) => return Err(reason),
            Err(Unsettled::Item(reason)) => {
                warnings.push(format!("global form {}: {reason}", record.id));
            }
        }
    }
    Ok(warnings)
}

fn suspend_lost(
    store: &mut grapt_store::EventStore,
    ids: &dyn IdAuthority,
    clock: &dyn ClockAuthority,
    record: &grapt_store::form::global_catalog::GlobalFormRecord,
) -> Result<(), Unsettled> {
    store
        .elect_writer(&AggregateId::Form(record.id.clone()))
        .map_err(|error| Unsettled::write(&error))?;
    if record.state == FormState::Pending {
        let event: EventId = format!("evt_{}", ids.mint().as_str())
            .parse()
            .map_err(|_| Unsettled::Item("recovery event identity".into()))?;
        FormService::suspend_on(
            store,
            &event,
            &record.id,
            FormSuspensionReason::ProcessLoss,
            clock.now().as_millis(),
        )
        .map_err(|error| Unsettled::form(&error))?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(super) struct FormProducer {
    pub(super) gateway: InboxGateway,
    pub(super) ids: Arc<OsRandomIds>,
    pub(super) clock: Arc<SystemClock>,
    pub(super) hub: Arc<DogfoodEventHub>,
    pub(super) hooks: Option<(grapt_types::SessionId, Arc<super::hooks::HookRuntime>)>,
}

impl FormProducer {
    fn event(&self) -> Result<EventId, String> {
        format!("evt_{}", self.ids.mint().as_str())
            .parse()
            .map_err(|_| "elicitation event identity".into())
    }

    pub(super) fn connect(&self, location: &str, server: &str) -> Result<LiveForms, String> {
        Ok(LiveForms {
            producer: self.clone(),
            location: LocationRef::new(location, None).map_err(|error| error.to_string())?,
            server: server.into(),
            // This token is local to one admitted call on one held connection.
            // It is never reconstructed from a server name or reused after process loss.
            connection: McpElicitationId::new(self.ids.mint().as_str())
                .ok_or("elicitation connection identity")?,
            pending: None,
            form_mode: true,
            url_mode: true,
            startup: false,
            progress: None,
        })
    }

    pub(super) fn connect_startup(
        &self,
        location: &str,
        server: &str,
    ) -> Result<LiveForms, String> {
        let mut forms = self.connect(location, server)?;
        forms.startup = true;
        Ok(forms)
    }
}

pub(super) struct LiveForms {
    producer: FormProducer,
    location: LocationRef,
    server: String,
    connection: McpElicitationId,
    pending: Option<FormId>,
    form_mode: bool,
    url_mode: bool,
    startup: bool,
    progress: Option<Arc<progress::LiveProgress>>,
}

impl LiveForms {
    pub(super) fn observe_progress(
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

impl super::mcp::channel::ServerRequestHandler for LiveForms {
    fn protocol(&mut self, revision: &str) {
        self.form_mode = matches!(revision, "2025-06-18" | "2025-11-25");
        self.url_mode = revision == "2025-11-25";
    }

    fn progress(&self) -> Option<Arc<dyn super::mcp::channel::ProgressObserver>> {
        self.progress
            .clone()
            .map(|progress| progress as Arc<dyn super::mcp::channel::ProgressObserver>)
    }

    fn cancelled(&mut self) -> Result<(), String> {
        self.suspend()
    }
    fn answer<'a>(
        &'a mut self,
        request: &'a grapt_mcp::incoming::ServerRequest,
        dispatch: Option<&'a grapt_store::form::global::CallDispatch>,
    ) -> grapt_runtime::BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let url = if request.params()["mode"] == "url" {
                if !self.url_mode {
                    return Err("URL elicitation was not negotiated".into());
                }
                Some(grapt_mcp::elicitation::UrlElicitation::parse(
                    request.params(),
                )?)
            } else {
                if !self.form_mode {
                    return Err("form elicitation was not negotiated".into());
                }
                None
            };
            let mut fields = match &url {
                Some(url) => url.fields(),
                None => grapt_store::form::elicitation::fields(request.params())?,
            };
            let message = request.params()["message"]
                .as_str()
                .filter(|text| text.len() <= 4096)
                .ok_or("elicitation message absent or too long")?;
            // An empty form still requires an explicit decision.
            let confirm_only = url.is_none() && fields.as_array().is_some_and(Vec::is_empty);
            if !self.has_recipient()? {
                return if confirm_only {
                    Ok(json!({"action":"decline"}))
                } else {
                    Err("elicitation has no live location-wide UI recipient".into())
                };
            }
            if confirm_only {
                fields = confirmation_fields();
            }
            let id: FormId = format!("frm_{}", self.producer.ids.mint().as_str())
                .parse()
                .map_err(|_| "elicitation form identity")?;
            let binding = GlobalFormBinding {
                elicitation: McpElicitationId::new(self.producer.ids.mint().as_str())
                    .ok_or("elicitation identity")?,
                connection: self.connection.clone(),
                location: self.location.clone(),
                // Observational, and ABSENT rather than invented when no call
                // frames this request. It records which dispatch raised the
                // form; it does not own it. Ownership stays
                // `FormOwner::Global(elicitation)` and the form's own sessionID
                // stays the literal "global" below.
                call: dispatch.cloned(),
            };
            let mut metadata = match &url {
                Some(url) => json!({"kind":"mcp-url-elicitation","server":self.server,
                    "message":url.message(),"url":url.url(),"host":url.host(),
                    // This is the SERVER's ID, never our local owner/correlation.
                    "elicitationId":url.id().as_str()}),
                None => json!({"kind":"mcp-elicitation","server":self.server,"message":message}),
            };
            if self.startup {
                metadata["startup"] = json!(true);
            }
            let info = json!({"id":id.as_str(),"sessionID":"global","title":format!("{} is requesting input",self.server),
                "metadata":metadata,"fields":fields});
            self.publish_form(&id, &binding, info)?;
            if let Some((session, hooks)) = &self.producer.hooks {
                if let Err(reason) = hooks
                    .fire(super::hooks::Event::WaitingForInput, session, None)
                    .await
                {
                    // This global form already exists for an in-flight call;
                    // a notifier cannot answer it or replay that MCP effect.
                    crate::diagnostics::report(format!("session {session}: WaitingForInput hook failed after MCP form creation: {reason}"));
                }
            }
            let answer = self.settle_answer(&id, &binding).await?;
            match (answer, &url) {
                (Some(answer), Some(url)) => url.response(&answer),
                (Some(answer), None) if confirm_only => confirmation_response(&answer),
                (Some(answer), None) => Ok(json!({"action":"accept","content":answer})),
                (None, _) => Ok(json!({"action":"cancel"})),
            }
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

fn confirmation_response(answer: &Value) -> Result<Value, String> {
    match answer["decision"].as_str() {
        Some("accept") => Ok(json!({"action":"accept","content":{}})),
        Some("decline") => Ok(json!({"action":"decline"})),
        _ => Err("elicitation answer is not an explicit accept or decline".into()),
    }
}

impl Drop for LiveForms {
    fn drop(&mut self) {
        // Best effort during a dropped future only. Normal call exits use the
        // explicit fallible settlement path; process loss is recovered at startup.
        if let Err(error) = self.suspend() {
            crate::diagnostics::report(format!("global form suspension failed: {error}"));
        }
    }
}

impl LiveForms {
    fn publish_form(
        &mut self,
        id: &FormId,
        binding: &GlobalFormBinding,
        info: Value,
    ) -> Result<(), String> {
        let event = self.producer.event()?;
        let gateway = self.producer.gateway.clone();
        let form = id.clone();
        let owner = binding.clone();
        let hub = Arc::clone(&self.producer.hub);
        let created_ms = self.producer.clock.now().as_millis();
        // Keep creation and installation of the drop guard in the same
        // poll so cancelling the future cannot orphan a committed form.
        super::read_projection::blocking(|| {
            gateway.exclusive_blocking(move |inbox| {
                FormService::check_global_capacity(inbox.store())
                    .map_err(|error| error.to_string())?;
                let aggregate = AggregateId::Form(form.clone());
                inbox
                    .store_mut()
                    .elect_writer(&aggregate)
                    .map_err(|error| error.to_string())?;
                if let Err(error) = FormService::create_global_on(
                    inbox.store_mut(),
                    &event,
                    &form,
                    &owner,
                    &info,
                    created_ms,
                ) {
                    inbox.store_mut().release_held_writer(&aggregate);
                    return Err(error.to_string());
                }
                super::global_form_events::publish(inbox, &hub, &form, &event);
                Ok(())
            })
        })
        .map_err(|error| error.to_string())??;
        self.pending = Some(id.clone());
        Ok(())
    }

    async fn settle_answer(
        &mut self,
        id: &FormId,
        binding: &GlobalFormBinding,
    ) -> Result<Option<Value>, String> {
        match self.wait_for_settlement(id, binding).await {
            Ok(answer) => {
                self.pending = None;
                Ok(answer)
            }
            Err(error) => {
                self.suspend()
                    .map_err(|settlement| format!("{error}; {settlement}"))?;
                Err(error)
            }
        }
    }

    async fn wait_for_settlement(
        &self,
        id: &FormId,
        binding: &GlobalFormBinding,
    ) -> Result<Option<Value>, String> {
        loop {
            let form = id.clone();
            let record =
                super::read_projection::on_inbox_writer(&self.producer.gateway, move |inbox| {
                    global_form(inbox.store(), &form)
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| "live elicitation disappeared".to_owned())
                })
                .await?;
            if &record.binding != binding {
                return Err("live elicitation binding changed".into());
            }
            match record.state {
                FormState::Answered(answer) => return Ok(Some(answer)),
                FormState::Cancelled => return Ok(None),
                FormState::Suspended(_) => return Err("elicitation lost its live owner".into()),
                FormState::Pending => {}
            }
            // The admitted form is durable. Its channel owns the wait bound
            // while authenticated renderers may disconnect and reconnect.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    fn has_recipient(&self) -> Result<bool, String> {
        self.producer
            .hub
            .has_global_form_recipient(&self.location)
            .map_err(|error| error.to_string())
    }

    pub(super) fn suspend(&mut self) -> Result<(), String> {
        let Some(id) = self.pending.clone() else {
            return Ok(());
        };
        let event = self.producer.event()?;
        let hub = Arc::clone(&self.producer.hub);
        let created_ms = self.producer.clock.now().as_millis();
        super::read_projection::blocking(|| {
            self.producer.gateway.exclusive_blocking(move |inbox| {
                let applied = FormService::suspend_on(
                    inbox.store_mut(),
                    &event,
                    &id,
                    FormSuspensionReason::Shutdown,
                    created_ms,
                )
                .map_err(|error| error.to_string())?;
                if applied == grapt_types::CasOutcome::Applied {
                    super::global_form_events::publish(inbox, &hub, &id, &event);
                }
                Ok::<_, String>(())
            })
        })
        .map_err(|error| error.to_string())??;
        self.pending = None;
        Ok(())
    }
}

/// Why one lost form was not settled: the database failing ends recovery,
/// anything about the form itself is a warning.
pub(in crate::dogfood) enum Unsettled {
    Storage(String),
    Item(String),
}

impl Unsettled {
    pub(in crate::dogfood) fn write(error: &grapt_store::WriteError) -> Self {
        if error.is_storage_failure() {
            Self::Storage(error.to_string())
        } else {
            Self::Item(error.to_string())
        }
    }

    pub(in crate::dogfood) fn form(error: &grapt_store::form::FormError) -> Self {
        if error.is_storage_failure() {
            Self::Storage(error.to_string())
        } else {
            Self::Item(error.to_string())
        }
    }
}
