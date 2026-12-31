//! The frozen per-form routes over the durable form owner.
//!
//! The two list routes answer "what is still blocking" and are served by the
//! unsettled projection elsewhere. These five answer a different question — what
//! ONE form is, what it ended up as, and how it settles — so they read through
//! the settled-inclusive by-id read and write through the form service.

use grapt_api::wire::{
    FormCancelApplicationError, FormCreateApplicationError, FormLookupApplicationError,
    FormReplyApplicationError, NoContent, SessionLookupApplicationError, UnknownErrorDto,
};
use grapt_api::ApplicationFuture;
use grapt_store::form::answer::{validate_answer, validate_fields};
use grapt_store::form::catalog::{
    form_by_id, form_id_exists, outlives_its_call, FormRecord, FormState,
};
use grapt_store::form::FormService;
use grapt_types::{CasOutcome, ClockAuthority, FormId, IdAuthority, SessionId};
use serde_json::{json, Value};

use crate::application::context;
use crate::application::support::{decode, invalid, static_dto};
use crate::application::ServerApplication;
use crate::questions::{self, Ending};
use crate::wire_dto::unknown;
use crate::writer_refusal::WriterRefusal;

#[cfg(test)]
#[path = "form_tests.rs"]
mod tests;

pub(crate) fn form_missing(id: &FormId) -> grapt_api::wire::FormNotFoundErrorDto {
    static_dto(json!({
        "_tag": "FormNotFoundError",
        "id": id.as_str(),
        "message": format!("Form not found: {}", id.as_str()),
    }))
}

pub(crate) fn form_settled(id: &FormId) -> grapt_api::wire::FormAlreadySettledErrorDto {
    static_dto(json!({
        "_tag": "FormAlreadySettledError",
        "id": id.as_str(),
        "message": format!("Form already settled: {}", id.as_str()),
    }))
}

pub(crate) fn form_invalid_answer(
    id: &FormId,
    message: &str,
) -> grapt_api::wire::FormInvalidAnswerErrorDto {
    static_dto(json!({
        "_tag": "FormInvalidAnswerError",
        "id": id.as_str(),
        "message": message,
    }))
}

/// Read one form's own record, or the refusal that says why it cannot be read.
///
/// A session that does not exist is a SESSION 404 and a form that does not
/// belong to it is a FORM 404: a caller must be able to tell "no such session"
/// from "no such form in this session", and the by-id read is already scoped to
/// the session so a form cannot be reached through a session that does not own
/// it.
fn record(
    store: &grapt_store::EventStore,
    session: &SessionId,
    id: &FormId,
) -> Result<FormRecord, FormLookupApplicationError> {
    match form_by_id(store, session, id) {
        Ok(Some(record)) => Ok(record),
        Ok(None) => Err(FormLookupApplicationError::FormNotFound(form_missing(id))),
        Err(error) => Err(FormLookupApplicationError::InvalidRequest(invalid(error))),
    }
}

fn read<T: Send + 'static>(
    application: &ServerApplication,
    session: SessionId,
    id: FormId,
    project: impl FnOnce(FormRecord, &FormId) -> Result<T, FormLookupApplicationError> + Send + 'static,
) -> ApplicationFuture<T, FormLookupApplicationError> {
    application.read_projection(
        move |read| {
            context::require_readable_session(read, &session).map_err(session_lookup)?;
            project(record(read.inbox().store(), &session, &id)?, &id)
        },
        |_| FormLookupApplicationError::Unavailable,
    )
}

pub(crate) fn list(
    application: &ServerApplication,
    session: SessionId,
) -> ApplicationFuture<grapt_api::wire::SessionFormListResponseDto, SessionLookupApplicationError> {
    application.read_projection(
        move |read| {
            context::require_readable_session(read, &session)?;
            let forms =
                grapt_store::form::catalog::pending_forms_for(read.inbox().store(), Some(&session))
                    .map_err(|error| {
                        SessionLookupApplicationError::InvalidRequest(invalid(error))
                    })?;
            decode(json!({"data": forms.into_iter().map(|form| form.info).collect::<Vec<_>>()}))
                .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))
        },
        |_| SessionLookupApplicationError::Unavailable,
    )
}

fn session_lookup(error: SessionLookupApplicationError) -> FormLookupApplicationError {
    match error {
        SessionLookupApplicationError::SessionNotFound(value) => {
            FormLookupApplicationError::SessionNotFound(value)
        }
        SessionLookupApplicationError::InvalidRequest(value) => {
            FormLookupApplicationError::InvalidRequest(value)
        }
        _ => FormLookupApplicationError::Unavailable,
    }
}

/// The frozen get route includes pending and suspended forms. A settled form
/// returns 404 here so clients looking for actionable work can use this route.
pub(crate) fn get(
    application: &ServerApplication,
    session: SessionId,
    id: FormId,
) -> ApplicationFuture<grapt_api::wire::FormResponseDto, FormLookupApplicationError> {
    read(application, session, id, |record, id| {
        if matches!(record.state, FormState::Answered(_) | FormState::Cancelled) {
            return Err(FormLookupApplicationError::FormNotFound(form_missing(id)));
        }
        decode(json!({"data": record.info}))
            .map_err(|error| FormLookupApplicationError::InvalidRequest(invalid(error)))
    })
}

/// Clients poll state after replying. It includes settled forms and their answers.
pub(crate) fn state(
    application: &ServerApplication,
    session: SessionId,
    id: FormId,
) -> ApplicationFuture<grapt_api::wire::FormStateResponseDto, FormLookupApplicationError> {
    read(application, session, id, |record, _| {
        state_response(&record.state)
    })
}

pub(crate) async fn settle_off_worker<T: Send + 'static, E: Send + 'static>(
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
    unknown: impl FnOnce() -> E,
) -> Result<T, E> {
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn_blocking(work);
    match tasks.join_next().await {
        Some(Ok(result)) => result,
        Some(Err(error)) => {
            crate::diagnostics::report(format!("form writer task failed: {error}"));
            Err(unknown())
        }
        None => Err(unknown()),
    }
}

pub(super) fn gateway_refusal<E>(
    error: grapt_store::gateway::GatewayError,
    unavailable: E,
    unknown: impl FnOnce() -> E,
) -> E {
    if error.nothing_committed() {
        unavailable
    } else {
        crate::diagnostics::report(format!(
            "form writer outcome could not be confirmed: {error}"
        ));
        unknown()
    }
}

fn creation_unconfirmed() -> FormCreateApplicationError {
    FormCreateApplicationError::Unknown(unknown(
        "The form may have been created. Reload the session's forms before retrying.",
    ))
}

pub(crate) fn settlement_unconfirmed() -> UnknownErrorDto {
    unknown("The form may have been updated. Reload its state before retrying.")
}

pub(crate) fn state_response(
    state: &FormState,
) -> Result<grapt_api::wire::FormStateResponseDto, FormLookupApplicationError> {
    use grapt_api::wire::*;
    use grapt_schema::Required;
    let state = match state {
        FormState::Pending => FormStateDto::Pending(Box::new(FormStatePendingDto::new(
            Required::new(FormPendingStatus::Pending),
        ))),
        FormState::Answered(answer) => FormStateDto::Answered(Box::new(FormStateAnsweredDto::new(
            Required::new(FormAnsweredStatus::Answered),
            Required::new(
                decode(answer.clone())
                    .map_err(|error| FormLookupApplicationError::InvalidRequest(invalid(error)))?,
            ),
        ))),
        FormState::Cancelled => FormStateDto::Cancelled(Box::new(FormStateCancelledDto::new(
            Required::new(FormCancelledStatus::Cancelled),
        ))),
        FormState::Suspended(reason) => {
            FormStateDto::Suspended(Box::new(FormStateSuspendedDto::new(
                Required::new(FormSuspendedStatus::Suspended),
                Required::new(match reason {
                    grapt_types::FormSuspensionReason::Shutdown => FormSuspendedReasonDto::Shutdown,
                    grapt_types::FormSuspensionReason::ProcessLoss => {
                        FormSuspendedReasonDto::ProcessLoss
                    }
                }),
            )))
        }
    };
    Ok(FormStateResponseDto::new(Required::new(state)))
}

pub(crate) fn create_and_notify(
    application: &ServerApplication,
    session: SessionId,
    request: grapt_api::wire::FormCreateRequestDto,
) -> ApplicationFuture<grapt_api::wire::FormResponseDto, FormCreateApplicationError> {
    let wake = application
        .coordination
        .wake_slots
        .reserve(&session)
        .map_err(|error| FormCreateApplicationError::InvalidRequest(invalid(error)));
    let application = application.clone();
    Box::pin(async move {
        let wake = wake?;
        let writer = application.clone();
        let target = session.clone();
        let response = settle_off_worker(
            move || create(&writer, target, request),
            creation_unconfirmed,
        )
        .await?;
        if let Err(reason) = wake
            .run_activity(application.executor.waiting_for_input(&session))
            .await
        {
            // The durable form still needs an answer; a notifier cannot cancel or replay it.
            crate::diagnostics::report(format!(
                "session {session}: WaitingForInput hook failed after form creation: {reason}"
            ));
        }
        Ok(response)
    })
}

pub(crate) fn create(
    application: &ServerApplication,
    session: SessionId,
    request: grapt_api::wire::FormCreateRequestDto,
) -> Result<grapt_api::wire::FormResponseDto, FormCreateApplicationError> {
    context::require_session(application, &session).map_err(|error| {
        match session_lookup(error) {
            FormLookupApplicationError::SessionNotFound(value) => {
                FormCreateApplicationError::SessionNotFound(value)
            }
            FormLookupApplicationError::InvalidRequest(value) => {
                FormCreateApplicationError::InvalidRequest(value)
            }
            _ => FormCreateApplicationError::Unavailable,
        }
    })?;
    let value = serde_json::to_value(request)
        .map_err(|error| FormCreateApplicationError::InvalidRequest(invalid(error)))?;
    let id: FormId = match value.get("id").and_then(Value::as_str) {
        Some(raw) => raw.parse().map_err(|_| {
            FormCreateApplicationError::InvalidRequest(invalid("form id is invalid"))
        })?,
        None => application
            .mint_form()
            .map_err(|error| FormCreateApplicationError::InvalidRequest(invalid(error)))?,
    };
    let Some(title) = value.get("title").and_then(Value::as_str) else {
        return Err(FormCreateApplicationError::InvalidRequest(invalid(
            "form title is absent",
        )));
    };
    let Some(fields) = value.get("fields") else {
        return Err(FormCreateApplicationError::InvalidRequest(invalid(
            "form fields are absent",
        )));
    };
    // The field SPEC is checked before anything is minted: a `when` that points
    // forward would mint a field that can never become active, and therefore a
    // form that can never be answered.
    if let Some(message) = validate_fields(fields) {
        return Err(FormCreateApplicationError::InvalidRequest(invalid(message)));
    }
    let event = application
        .mint_event()
        .map_err(|error| FormCreateApplicationError::InvalidRequest(invalid(error)))?;
    let created_ms = application.clock.now().as_millis();

    let title = title.to_owned();
    let fields = fields.clone();
    let response = decode(json!({"data": {
        "id": id.as_str(),
        "sessionID": session.as_str(),
        "title": title,
        "fields": fields,
    }}))
    .map_err(|error| FormCreateApplicationError::InvalidRequest(invalid(error)))?;
    let hub = application.hub.clone();
    application
        .inbox_gateway()
        .exclusive_blocking(move |held| {
            // Check the ID across all Sessions on the same writer as the
            // insert. A collision stays a 409 and cannot append a duplicate
            // creation event that the by-ID reader would refuse.
            if form_id_exists(held.store(), &id)
                .map_err(|error| FormCreateApplicationError::InvalidRequest(invalid(error)))?
            {
                return Err(FormCreateApplicationError::Conflict(static_dto(json!({
                    "_tag": "ConflictError",
                    "message": format!("Form already exists: {}", id.as_str()),
                }))));
            }
            FormService::create_on(
                held.store_mut(),
                &event,
                &id,
                &session,
                &title,
                &fields,
                created_ms,
            )
            .map_err(|error| FormCreateApplicationError::InvalidRequest(invalid(error)))?;
            crate::application::input_events::publish_id(held, &hub, &session, &event);
            Ok(response)
        })
        .map_err(|error| {
            gateway_refusal(
                error,
                FormCreateApplicationError::Unavailable,
                creation_unconfirmed,
            )
        })?
}

// Validate the durable record before electing a writer. The settlement CAS
// still determines which competing answer or cancel wins.
fn writer_record(
    application: &ServerApplication,
    session: &SessionId,
    id: &FormId,
) -> Result<FormRecord, FormLookupApplicationError> {
    let session = session.clone();
    let id = id.clone();
    application
        .inbox_gateway()
        .exclusive_blocking(move |inbox| record(inbox.store(), &session, &id))
        .map_err(|error| {
            crate::diagnostics::report(format!("form settlement lookup failed: {error}"));
            FormLookupApplicationError::Unavailable
        })?
}

pub(crate) fn reply(
    application: &ServerApplication,
    session: SessionId,
    id: FormId,
    request: grapt_api::wire::FormReplyRequestDto,
) -> Result<NoContent, FormReplyApplicationError> {
    let value = serde_json::to_value(request)
        .map_err(|error| FormReplyApplicationError::InvalidRequest(invalid(error)))?;
    let Some(answer) = value.get("answer") else {
        return Err(FormReplyApplicationError::InvalidRequest(invalid(
            "form answer is absent",
        )));
    };
    context::require_session(application, &session)
        .map_err(session_lookup)
        .map_err(reply_lookup)?;
    let record = writer_record(application, &session, &id).map_err(reply_lookup)?;
    if matches!(record.state, FormState::Answered(_) | FormState::Cancelled) {
        return Err(FormReplyApplicationError::FormAlreadySettled(form_settled(
            &id,
        )));
    }
    let fields = record.info.get("fields").ok_or_else(|| {
        FormReplyApplicationError::InvalidRequest(invalid("form fields are absent"))
    })?;
    if let Some(message) = validate_answer(fields, answer) {
        return Err(FormReplyApplicationError::FormInvalidAnswer(
            form_invalid_answer(&id, &message),
        ));
    }
    // Reuse the Session owner after restart; a cached stale epoch stays fenced.
    application
        .ensure_session_writer(&session)
        .map_err(WriterRefusal::lookup)
        .map_err(session_lookup)
        .map_err(reply_lookup)?;
    let event = application
        .mint_event()
        .map_err(|error| FormReplyApplicationError::InvalidRequest(invalid(error)))?;
    let created_ms = application.clock.now().as_millis();
    let hub = application.hub.clone();
    let answer = answer.clone();
    application
        .inbox_gateway()
        .exclusive_blocking(move |held| {
            let outcome = if outlives_its_call(&record.info) {
                let question = (&session, &id, &record.info);
                questions::end_on(held, &hub, question, Ending::Answered(&answer), created_ms)
                    .map_err(|error| FormReplyApplicationError::InvalidRequest(invalid(error)))?
            } else {
                let outcome =
                    FormService::answer_on(held.store_mut(), &event, &id, &answer, created_ms)
                        .map_err(|error| {
                            FormReplyApplicationError::InvalidRequest(invalid(error))
                        })?;
                if outcome == CasOutcome::Applied {
                    crate::application::input_events::publish_id(held, &hub, &session, &event);
                }
                outcome
            };
            match outcome {
                CasOutcome::Applied => Ok(NoContent),
                CasOutcome::AlreadyTerminal => Err(FormReplyApplicationError::FormAlreadySettled(
                    form_settled(&id),
                )),
                CasOutcome::NotLive => {
                    Err(FormReplyApplicationError::FormNotFound(form_missing(&id)))
                }
            }
        })
        .map_err(|error| {
            gateway_refusal(error, FormReplyApplicationError::Unavailable, || {
                FormReplyApplicationError::Unknown(settlement_unconfirmed())
            })
        })?
}

pub(crate) fn cancel(
    application: &ServerApplication,
    session: SessionId,
    id: FormId,
) -> Result<NoContent, FormCancelApplicationError> {
    context::require_session(application, &session)
        .map_err(session_lookup)
        .map_err(cancel_lookup)?;
    let record = writer_record(application, &session, &id).map_err(cancel_lookup)?;
    if matches!(record.state, FormState::Answered(_) | FormState::Cancelled) {
        return Err(FormCancelApplicationError::FormAlreadySettled(
            form_settled(&id),
        ));
    }
    application
        .ensure_session_writer(&session)
        .map_err(WriterRefusal::lookup)
        .map_err(session_lookup)
        .map_err(cancel_lookup)?;
    let event = application
        .mint_event()
        .map_err(|error| FormCancelApplicationError::InvalidRequest(invalid(error)))?;
    let created_ms = application.clock.now().as_millis();
    let hub = application.hub.clone();
    application
        .inbox_gateway()
        .exclusive_blocking(move |held| {
            let outcome = if outlives_its_call(&record.info) {
                let question = (&session, &id, &record.info);
                questions::end_on(held, &hub, question, Ending::Declined, created_ms)
                    .map_err(|error| FormCancelApplicationError::InvalidRequest(invalid(error)))?
            } else {
                let outcome = FormService::cancel_on(held.store_mut(), &event, &id, created_ms)
                    .map_err(|error| FormCancelApplicationError::InvalidRequest(invalid(error)))?;
                if outcome == CasOutcome::Applied {
                    crate::application::input_events::publish_id(held, &hub, &session, &event);
                }
                outcome
            };
            match outcome {
                CasOutcome::Applied => Ok(NoContent),
                CasOutcome::AlreadyTerminal => Err(FormCancelApplicationError::FormAlreadySettled(
                    form_settled(&id),
                )),
                CasOutcome::NotLive => {
                    Err(FormCancelApplicationError::FormNotFound(form_missing(&id)))
                }
            }
        })
        .map_err(|error| {
            gateway_refusal(error, FormCancelApplicationError::Unavailable, || {
                FormCancelApplicationError::Unknown(settlement_unconfirmed())
            })
        })?
}

// A lookup refusal carries into a settlement route unchanged: the same absence
// must not become a different answer because the caller was writing.
pub(crate) fn reply_lookup(error: FormLookupApplicationError) -> FormReplyApplicationError {
    match error {
        FormLookupApplicationError::Unavailable => FormReplyApplicationError::Unavailable,
        FormLookupApplicationError::InvalidRequest(value) => {
            FormReplyApplicationError::InvalidRequest(value)
        }
        FormLookupApplicationError::SessionNotFound(value) => {
            FormReplyApplicationError::SessionNotFound(value)
        }
        FormLookupApplicationError::FormNotFound(value) => {
            FormReplyApplicationError::FormNotFound(value)
        }
    }
}

pub(crate) fn cancel_lookup(error: FormLookupApplicationError) -> FormCancelApplicationError {
    match error {
        FormLookupApplicationError::Unavailable => FormCancelApplicationError::Unavailable,
        FormLookupApplicationError::InvalidRequest(value) => {
            FormCancelApplicationError::InvalidRequest(value)
        }
        FormLookupApplicationError::SessionNotFound(value) => {
            FormCancelApplicationError::SessionNotFound(value)
        }
        FormLookupApplicationError::FormNotFound(value) => {
            FormCancelApplicationError::FormNotFound(value)
        }
    }
}

impl ServerApplication {
    fn mint_form(&self) -> Result<FormId, crate::application::IdentityMintError> {
        format!("frm_{}", self.ids.mint().as_str())
            .parse()
            .map_err(crate::application::IdentityMintError::Form)
    }
}
