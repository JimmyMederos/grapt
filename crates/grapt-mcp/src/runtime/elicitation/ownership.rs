//! Who may see and answer one elicitation: everyone at its folder, or only the
//! Session whose own connection asked.
use super::RequestError;
use grapt_store::form::{
    catalog::{form_by_id, FormState},
    global::GlobalFormBinding,
    global_catalog::global_form,
    service::FormPresentation,
    FormService,
};
use grapt_store::{AggregateId, EventStore, WriteError};
use grapt_types::{CasOutcome, EventId, FormId, FormSuspensionReason, SessionId};
use serde_json::Value;

#[derive(Debug, Clone)]
pub(super) enum Owner {
    Location(Box<GlobalFormBinding>),
    Session(SessionId),
}

impl Owner {
    pub(super) fn session(&self) -> Option<&SessionId> {
        match self {
            Self::Location(_) => None,
            Self::Session(session) => Some(session),
        }
    }

    pub(super) fn create(
        &self,
        store: &mut EventStore,
        event: &EventId,
        form: &FormId,
        info: &Value,
        created_ms: i64,
    ) -> Result<(), RequestError> {
        match self {
            Self::Location(binding) => {
                FormService::check_global_capacity(store)?;
                let aggregate = AggregateId::Form(form.clone());
                store.elect_writer(&aggregate)?;
                FormService::create_global_on(store, event, form, binding, info, created_ms)
                    .map_err(|error| {
                        store.release_held_writer(&aggregate);
                        RequestError::Form(error)
                    })
            }
            Self::Session(session) => {
                // A turn already writes for its Session; a server that asks
                // while it starts may be the first to.
                let aggregate = AggregateId::Session(session.clone());
                if let Err(WriteError::NotElected { .. }) = store.fencing_token(&aggregate) {
                    store.elect_writer(&aggregate)?;
                }
                let presentation = FormPresentation {
                    title: info["title"].as_str().unwrap_or_default(),
                    fields: &info["fields"],
                    metadata: Some(&info["metadata"]),
                };
                let created = FormService::create_presented_on(
                    store,
                    event,
                    form,
                    session,
                    presentation,
                    created_ms,
                );
                Ok(created?)
            }
        }
    }

    pub(super) fn state(
        &self,
        store: &EventStore,
        form: &FormId,
    ) -> Result<FormState, RequestError> {
        match self {
            Self::Location(binding) => {
                let record = global_form(store, form)?.ok_or(RequestError::FormMissing)?;
                if record.binding != **binding {
                    return Err(RequestError::BindingChanged);
                }
                Ok(record.state)
            }
            Self::Session(session) => form_by_id(store, session, form)
                .map_err(|error| RequestError::SessionForm(Box::new(error)))?
                .map(|record| record.state)
                .ok_or(RequestError::FormMissing),
        }
    }

    /// Settle a form whose wait ended. A Session's is cancelled, as its other
    /// questions are: left open it would count against what the Session may ask
    /// and offer an answer nobody reads.
    pub(super) fn lose(
        &self,
        store: &mut EventStore,
        event: &EventId,
        form: &FormId,
        created_ms: i64,
    ) -> Result<CasOutcome, RequestError> {
        let reason = FormSuspensionReason::Shutdown;
        Ok(match self {
            Self::Location(_) => FormService::suspend_on(store, event, form, reason, created_ms),
            Self::Session(_) => FormService::cancel_on(store, event, form, created_ms),
        }?)
    }
}
