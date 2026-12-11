//! Authenticated compatibility routes for location-scoped MCP forms.
use crate::application::{
    support::{decode, invalid},
    ServerApplication,
};
use crate::{form, locations};
use grapt_api::wire::*;
use grapt_store::form::{
    catalog::FormState,
    global_catalog::{global_form, GlobalFormRecord},
    FormService,
};
use grapt_types::{CasOutcome, ClockAuthority, FormId};
use serde_json::json;

#[cfg(test)]
#[path = "global_form_tests.rs"]
mod tests;

async fn selected_location(
    app: &ServerApplication,
    query: &ProjectCurrentLocationQueryDto,
) -> Result<grapt_types::LocationRef, FormLookupApplicationError> {
    let location = locations::resolve(&app.catalog_snapshot(), query)
        .await
        .map_err(|error| FormLookupApplicationError::InvalidRequest(invalid(error)))?;
    grapt_types::LocationRef::new(&location.directory, None)
        .map_err(|error| FormLookupApplicationError::InvalidRequest(invalid(error)))
}

fn record(
    store: &grapt_store::EventStore,
    id: &FormId,
    selected: &grapt_types::LocationRef,
) -> Result<GlobalFormRecord, FormLookupApplicationError> {
    let record = global_form(store, id)
        .map_err(|error| FormLookupApplicationError::InvalidRequest(invalid(error)))?
        .ok_or_else(|| FormLookupApplicationError::FormNotFound(form::form_missing(id)))?;
    if record.binding.location.canonical_id() != selected.canonical_id() {
        return Err(FormLookupApplicationError::FormNotFound(
            form::form_missing(id),
        ));
    }
    Ok(record)
}

pub(crate) fn projected_info(mut record: GlobalFormRecord) -> serde_json::Value {
    if record.info["metadata"]["startup"] == true {
        // Keep list and reply-preflight reads identical without persisting a
        // transient state hint in the form's origin metadata.
        record.info["metadata"]["startupPending"] = json!(record.state == FormState::Pending);
    }
    record.info
}

pub(crate) async fn get(
    app: ServerApplication,
    id: FormId,
    query: ProjectCurrentLocationQueryDto,
) -> Result<FormResponseDto, FormLookupApplicationError> {
    let selected = selected_location(&app, &query).await?;
    app.read_projection(
        move |read| {
            let record = record(read.inbox().store(), &id, &selected)?;
            if matches!(record.state, FormState::Answered(_) | FormState::Cancelled) {
                return Err(FormLookupApplicationError::FormNotFound(
                    form::form_missing(&id),
                ));
            }
            decode(json!({"data":projected_info(record)}))
                .map_err(|error| FormLookupApplicationError::InvalidRequest(invalid(error)))
        },
        |_| FormLookupApplicationError::Unavailable,
    )
    .await
}

pub(crate) async fn state(
    app: ServerApplication,
    id: FormId,
    query: ProjectCurrentLocationQueryDto,
) -> Result<FormStateResponseDto, FormLookupApplicationError> {
    let selected = selected_location(&app, &query).await?;
    app.read_projection(
        move |read| {
            let record = record(read.inbox().store(), &id, &selected)?;
            form::state_response(&record.state)
        },
        |_| FormLookupApplicationError::Unavailable,
    )
    .await
}

pub(crate) async fn reply(
    app: ServerApplication,
    id: FormId,
    query: ProjectCurrentLocationQueryDto,
    request: FormReplyRequestDto,
) -> Result<NoContent, FormReplyApplicationError> {
    let selected = selected_location(&app, &query)
        .await
        .map_err(form::reply_lookup)?;
    let value = serde_json::to_value(request)
        .map_err(|error| FormReplyApplicationError::InvalidRequest(invalid(error)))?;
    let answer = value
        .get("answer")
        .ok_or_else(|| FormReplyApplicationError::InvalidRequest(invalid("answer absent")))?;
    let answer = answer.clone();
    let event = app
        .mint_event()
        .map_err(|error| FormReplyApplicationError::InvalidRequest(invalid(error)))?;
    let gateway = app.inbox_gateway();
    form::settle_off_worker(
        move || {
            gateway
                .exclusive_blocking(move |inbox| {
                    let record =
                        record(inbox.store(), &id, &selected).map_err(form::reply_lookup)?;
                    if let Some(error) =
                        grapt_store::form::answer::validate_answer(&record.info["fields"], &answer)
                    {
                        return Err(FormReplyApplicationError::FormInvalidAnswer(
                            form::form_invalid_answer(&id, &error),
                        ));
                    }
                    let outcome = FormService::answer_global_on(
                        inbox.store_mut(),
                        &event,
                        &id,
                        &record.binding,
                        &answer,
                        app.clock.now().as_millis(),
                    )
                    .map_err(|error| FormReplyApplicationError::InvalidRequest(invalid(error)))?;
                    match outcome {
                        CasOutcome::Applied => {
                            crate::global_form_events::publish(inbox, &app.hub, &id, &event);
                            Ok(NoContent)
                        }
                        CasOutcome::AlreadyTerminal => Err(
                            FormReplyApplicationError::FormAlreadySettled(form::form_settled(&id)),
                        ),
                        CasOutcome::NotLive => Err(FormReplyApplicationError::FormNotFound(
                            form::form_missing(&id),
                        )),
                    }
                })
                .map_err(|error| {
                    form::gateway_refusal(error, FormReplyApplicationError::Unavailable, || {
                        FormReplyApplicationError::Unknown(form::settlement_unconfirmed())
                    })
                })?
        },
        || FormReplyApplicationError::Unknown(form::settlement_unconfirmed()),
    )
    .await
}

pub(crate) async fn cancel(
    app: ServerApplication,
    id: FormId,
    query: ProjectCurrentLocationQueryDto,
) -> Result<NoContent, FormCancelApplicationError> {
    let selected = selected_location(&app, &query)
        .await
        .map_err(form::cancel_lookup)?;
    let event = app
        .mint_event()
        .map_err(|error| FormCancelApplicationError::InvalidRequest(invalid(error)))?;
    let gateway = app.inbox_gateway();
    form::settle_off_worker(
        move || {
            gateway
                .exclusive_blocking(move |inbox| {
                    let record =
                        record(inbox.store(), &id, &selected).map_err(form::cancel_lookup)?;
                    let outcome = FormService::cancel_global_on(
                        inbox.store_mut(),
                        &event,
                        &id,
                        &record.binding,
                        app.clock.now().as_millis(),
                    )
                    .map_err(|error| FormCancelApplicationError::InvalidRequest(invalid(error)))?;
                    match outcome {
                        CasOutcome::Applied => {
                            crate::global_form_events::publish(inbox, &app.hub, &id, &event);
                            Ok(NoContent)
                        }
                        CasOutcome::AlreadyTerminal => Err(
                            FormCancelApplicationError::FormAlreadySettled(form::form_settled(&id)),
                        ),
                        CasOutcome::NotLive => Err(FormCancelApplicationError::FormNotFound(
                            form::form_missing(&id),
                        )),
                    }
                })
                .map_err(|error| {
                    form::gateway_refusal(error, FormCancelApplicationError::Unavailable, || {
                        FormCancelApplicationError::Unknown(form::settlement_unconfirmed())
                    })
                })?
        },
        || FormCancelApplicationError::Unknown(form::settlement_unconfirmed()),
    )
    .await
}
