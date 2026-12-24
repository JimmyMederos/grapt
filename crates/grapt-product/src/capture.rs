//! The capture application port for the dogfood composition (charter
//! EVENT-STREAM-REPLAY-CURSOR-01, revision 8, obligation B4).
//!
//! The API route (`grapt-api/src/wire/capture.rs`) owns the wire protocol and
//! the store owns the durable rows; this module is the product-side
//! projection between them, and its law is:
//!
//! - A durable row whose wire payload is fully reconstructable from the
//!   stored row projects to [`CapturePageRow::Event`], rebuilt exactly the
//!   way the live sink rebuilds it (`input_events`, `step_events`,
//!   `execution/observations`, `continuation/compaction`), so replay and
//!   live delivery cannot diverge on the same committed fact.
//! - A durable row whose wire payload depends on non-durable state - the v2
//!   compaction descriptor that retains history by reference, an assistant
//!   opening with no executor-captured selection, a permission ask committed
//!   without replay coordinates - projects to [`CapturePageRow::Skipped`]
//!   carrying the stored kind. The named skip keeps the cursor coordinate
//!   advancing, so replay stays exactly-once and resumable. This extends the
//!   store's `SkippedUnknownKind` law from kinds the reader does not know to
//!   kinds it knows but cannot project; it is not a generic feed framework,
//!   which the charter rejects.
//! - A row whose stored `sessionID` field, when present, disagrees with the
//!   coordinate's aggregate is corruption: the whole page refuses
//!   ([`CapturePageError::CorruptRow`]) and the stream ends in a
//!   `corrupt-row` terminal. A projection that lies about identity is worse
//!   than a refused page. Absence is not disagreement: most durable payload
//!   shapes carry no `sessionID`, and the DTO decode enforces its presence
//!   wherever a payload requires one.
//!
//! Durable kinds this reader does not project, by design: `session.created`
//! and the content, usage, step-terminal and tool rows (their wire payloads
//! are assembled by the history serializer and the executor from non-durable
//! state), and `session.compaction.ended.2` (references-only descriptor).
use grapt_api::wire::{
    AggregateIdDto, CapturePage, CapturePageError, CapturePageRow, CompactionEndedData,
    CompactionReason, DogfoodEvent, DtoString, DurableEvent, DurableEventRef, ExecutionFailedData,
    ExecutionInterruptedData, ExecutionSucceededData, FiniteF64, InterruptReason, StepStartedData,
    Utf16Text, WireId,
};
use grapt_api::{ApplicationFuture, CaptureApplicationPort, SealedPrincipal};
use grapt_store::{
    CaptureReadError, CaptureRow as StoredCaptureRow, DecodedEvent, MAX_CAPTURE_PAGE_ROWS,
};
use grapt_types::{
    CaptureCoordinate, CaptureCursor, CaptureInterest, EventId, ExecutionId, PermissionReply,
};
use serde_json::Value;

use crate::application::support::decode;
use crate::application::{read_projection, ServerApplication};

#[cfg(test)]
#[path = "capture_agent_mail_tests.rs"]
mod agent_mail_tests;
#[cfg(test)]
#[path = "capture_permission_tests.rs"]
mod permission_tests;

impl CaptureApplicationPort for ServerApplication {
    fn capture_page(
        &self,
        _principal: SealedPrincipal,
        interest: CaptureInterest,
        cursor: CaptureCursor,
    ) -> ApplicationFuture<CapturePage, CapturePageError> {
        let gateway = self.inbox_gateway();
        Box::pin(async move {
            // Replay pages read on the writer, off the async workers.
            let page = read_projection::on_inbox_writer(&gateway, move |inbox| {
                Ok(inbox
                    .store()
                    .read_capture_page(&interest, &cursor, MAX_CAPTURE_PAGE_ROWS))
            })
            .await
            .map_err(unavailable)?
            .map_err(map_read_error)?;
            let rows = page
                .rows
                .into_iter()
                .map(map_row)
                .collect::<Result<Vec<CapturePageRow>, _>>()?;
            Ok(CapturePage {
                rows,
                continuation: page.continuation,
            })
        })
    }

    fn count_capture_aggregates(
        &self,
        _principal: SealedPrincipal,
        interest: CaptureInterest,
    ) -> ApplicationFuture<u64, CapturePageError> {
        let gateway = self.inbox_gateway();
        Box::pin(async move {
            read_projection::on_inbox_writer(&gateway, move |inbox| {
                Ok(inbox.store().count_capture_aggregates(&interest))
            })
            .await
            .map_err(unavailable)?
            .map_err(map_read_error)
        })
    }
}

fn unavailable(error: read_projection::InboxDispatchError) -> CapturePageError {
    CapturePageError::UnreadableStore {
        detail: bounded_detail(&error.to_string()),
    }
}

fn map_read_error(error: CaptureReadError) -> CapturePageError {
    match error {
        CaptureReadError::Cursor(cursor) => CapturePageError::Cursor(cursor),
        CaptureReadError::CorruptRow { id, detail } => CapturePageError::CorruptRow {
            id: bounded(&id),
            detail: bounded_detail(&detail),
        },
        CaptureReadError::UnreadableStore { detail } => CapturePageError::UnreadableStore {
            detail: bounded_detail(&detail),
        },
        CaptureReadError::PageLimitZero => CapturePageError::UnreadableStore {
            detail: bounded("the store refused the bounded capture page limit"),
        },
    }
}

fn map_row(row: StoredCaptureRow) -> Result<CapturePageRow, CapturePageError> {
    match row {
        StoredCaptureRow::SkippedUnknownKind { coordinate, kind } => Ok(CapturePageRow::Skipped {
            coordinate,
            kind: bounded_detail(&kind.to_string()),
        }),
        StoredCaptureRow::Event { coordinate, event } => map_event(coordinate, event),
    }
}

fn map_event(
    coordinate: CaptureCoordinate,
    event: DecodedEvent,
) -> Result<CapturePageRow, CapturePageError> {
    check_stored_identity(&event)?;
    let kind = event.kind.as_str();
    if is_agent_mail(kind, &event)? {
        return Ok(skip_row(coordinate, kind));
    }
    let (envelope, session) = Envelope::of(kind, &event)?;
    let dogfood = match kind {
        "session.input.admitted.1" => Some(DogfoodEvent::InputAdmitted(
            envelope.wrap(
                crate::application::input_events::admitted_data(event.data)
                    .map_err(|detail| corrupt_row(&event.id, detail.to_string()))?,
            ),
        )),
        "session.input.promoted.1" => Some(DogfoodEvent::InputPromoted(
            envelope.wrap(decode_row(event.data, &event.id)?),
        )),
        "session.agent.selected.1" => Some(DogfoodEvent::AgentSelected(
            envelope.wrap(decode_row(event.data, &event.id)?),
        )),
        "session.model.selected.1" => Some(DogfoodEvent::ModelSelected(
            envelope.wrap(decode_row(event.data, &event.id)?),
        )),
        "session.subagent-model.selected.1" => Some(DogfoodEvent::SubagentModelSelected(
            envelope.wrap(decode_row(event.data, &event.id)?),
        )),
        "session.subagent-model.cleared.1" => Some(DogfoodEvent::SubagentModelCleared(
            envelope.wrap(decode_row(event.data, &event.id)?),
        )),
        "permission.asked.2" => permission_asked(envelope, &event)?,
        "permission.replied.2" => permission_replied(envelope, &event)?,
        "permission.cancelled.1" => {
            check_permission_cancelled(&event)?;
            Some(DogfoodEvent::PermissionCancelled(
                envelope.wrap(decode_row(event.data, &event.id)?),
            ))
        }
        "session.execution.started.1" => Some(DogfoodEvent::ExecutionStarted(envelope.wrap(
            ExecutionSucceededData::new(session, stored_execution(&event, &event.id)?),
        ))),
        "session.execution.succeeded.1" => Some(DogfoodEvent::ExecutionSucceeded(envelope.wrap(
            ExecutionSucceededData::new(session, stored_execution(&event, &event.id)?),
        ))),
        "session.execution.failed.1" => Some(DogfoodEvent::ExecutionFailed(
            envelope.wrap(execution_failed(session, &event)?),
        )),
        "session.execution.interrupted.1" => Some(DogfoodEvent::ExecutionInterrupted(
            envelope.wrap(ExecutionInterruptedData::new(
                session,
                stored_execution(&event, &event.id)?,
                stored_interrupt_reason(&event, &event.id)?,
            )),
        )),
        "session.compaction.ended.1" => Some(DogfoodEvent::CompactionEnded(
            envelope.wrap(compaction_ended(session, &event)?),
        )),
        "session.assistant-message.opened.1" | "session.assistant-message.opened.2" => {
            step_started(kind, envelope, session, &event)?
        }
        _ => None,
    };
    Ok(match dogfood {
        Some(dogfood) => CapturePageRow::Event {
            coordinate,
            event: Box::new(dogfood),
        },
        None => skip_row(coordinate, kind),
    })
}

/// A stored `sessionID` that disagrees with the coordinate, or a negative
/// timestamp, is corruption that refuses the whole page.
fn check_stored_identity(event: &DecodedEvent) -> Result<(), CapturePageError> {
    if let Some(stored_session) = event.data.get("sessionID").and_then(Value::as_str) {
        if stored_session != event.aggregate_id.as_str() {
            return Err(corrupt_row(
                &event.id,
                "stored sessionID disagrees with the row coordinate",
            ));
        }
    }
    if event.created_ms < 0 {
        return Err(corrupt_row(
            &event.id,
            "stored created timestamp is negative",
        ));
    }
    Ok(())
}

/// Agent mail has typed canonical input classes, not a user-input wire DTO.
/// Its cursor coordinate is preserved without inventing user speech; mail
/// that does not decode as typed agent mail is corruption.
fn is_agent_mail(kind: &str, event: &DecodedEvent) -> Result<bool, CapturePageError> {
    if kind != "session.input.admitted.1"
        || !matches!(
            event.data.pointer("/input/type").and_then(Value::as_str),
            Some("operation-delivery" | "agent-message")
        )
    {
        return Ok(false);
    }
    if !matches!(
        grapt_session::inbox::InboxEvent::decode("session.input.admitted", 1, &event.data)
            .map_err(|error| corrupt_row(&event.id, error.to_string()))?,
        Some(
            grapt_session::inbox::InboxEvent::OperationDeliveryAdmitted { .. }
                | grapt_session::inbox::InboxEvent::AgentMessageAdmitted(_)
        )
    ) {
        return Err(corrupt_row(&event.id, "invalid typed agent mail"));
    }
    Ok(true)
}

/// The wire identity, time and durable reference every projected event
/// carries, rebuilt from the stored row.
struct Envelope {
    id: WireId<EventId>,
    created: FiniteF64,
    reference: DurableEventRef,
}

impl Envelope {
    fn of(
        kind: &str,
        event: &DecodedEvent,
    ) -> Result<(Self, WireId<grapt_types::SessionId>), CapturePageError> {
        let id = WireId::parse(event.id.as_str().to_owned()).ok_or_else(|| {
            corrupt_row(&event.id, "stored event identity is not a wire identity")
        })?;
        let session = WireId::parse(event.aggregate_id.as_str().to_owned()).ok_or_else(|| {
            corrupt_row(
                &event.id,
                "stored aggregate identity is not a wire identity",
            )
        })?;
        let created = FiniteF64::try_new(event.created_ms as f64)
            .map_err(|detail| corrupt_row(&event.id, detail))?;
        let aggregate = AggregateIdDto::try_new(event.aggregate_id.as_str())
            .map_err(|detail| corrupt_row(&event.id, detail))?;
        let reference = match kind {
            "permission.asked.2" | "permission.replied.2" => {
                DurableEventRef::version_two(aggregate, event.seq.value().into())
            }
            _ => DurableEventRef::new(aggregate, event.seq.value().into()),
        };
        Ok((
            Self {
                id,
                created,
                reference,
            },
            session,
        ))
    }

    fn wrap<D>(self, data: D) -> DurableEvent<D> {
        DurableEvent::new(self.id, self.created, self.reference, data)
    }
}

fn decode_row<T: serde::de::DeserializeOwned>(
    data: Value,
    id: &EventId,
) -> Result<T, CapturePageError> {
    decode(data).map_err(|detail| corrupt_row(id, detail.to_string()))
}

/// An ask committed without replay coordinates cannot be projected.
fn permission_asked(
    envelope: Envelope,
    event: &DecodedEvent,
) -> Result<Option<DogfoodEvent>, CapturePageError> {
    let Some(grapt_permission::PermissionEvent::Asked {
        id: permission,
        session: owner,
        action,
        coordinates: Some(coordinates),
    }) = grapt_permission::PermissionEvent::decode("permission.asked", 2, &event.data)
        .map_err(|error| corrupt_row(&event.id, error.to_string()))?
    else {
        return Ok(None);
    };
    let mut data = serde_json::json!({
        "id": permission.as_str(),
        "sessionID": owner.as_str(),
        "action": action,
        "resources": coordinates.resources,
    });
    if let Some(save) = coordinates.save {
        data["save"] = serde_json::json!(save);
    }
    if let Some(metadata) = coordinates.metadata {
        data["metadata"] = metadata;
    }
    if let Some(source) = coordinates.source {
        data["source"] = source;
    }
    crate::permission_view::include_preview(&mut data);
    Ok(Some(DogfoodEvent::PermissionAsked(
        envelope.wrap(decode_row(data, &event.id)?),
    )))
}

fn permission_replied(
    envelope: Envelope,
    event: &DecodedEvent,
) -> Result<Option<DogfoodEvent>, CapturePageError> {
    let Some(grapt_permission::PermissionEvent::Replied {
        request,
        session: owner,
        reply,
        ..
    }) = grapt_permission::PermissionEvent::decode("permission.replied", 2, &event.data)
        .map_err(|error| corrupt_row(&event.id, error.to_string()))?
    else {
        return Ok(None);
    };
    let reply = match reply {
        PermissionReply::Once => "once",
        PermissionReply::Always => "always",
        PermissionReply::Session => "session",
        PermissionReply::Reject => "reject",
    };
    let data = serde_json::json!({
        "sessionID": owner.as_str(),
        "requestID": request.as_str(),
        "reply": reply,
    });
    Ok(Some(DogfoodEvent::PermissionReplied(
        envelope.wrap(decode_row(data, &event.id)?),
    )))
}

fn check_permission_cancelled(event: &DecodedEvent) -> Result<(), CapturePageError> {
    if !matches!(
        grapt_permission::PermissionEvent::decode("permission.cancelled", 1, &event.data)
            .map_err(|error| corrupt_row(&event.id, error.to_string()))?,
        Some(grapt_permission::PermissionEvent::Cancelled { .. })
    ) {
        return Err(corrupt_row(
            &event.id,
            "permission cancellation could not be decoded",
        ));
    }
    Ok(())
}

fn execution_failed(
    session: WireId<grapt_types::SessionId>,
    event: &DecodedEvent,
) -> Result<ExecutionFailedData, CapturePageError> {
    Ok(ExecutionFailedData::new(
        session,
        stored_execution(event, &event.id)?,
        decode_row(
            event.data.get("error").cloned().ok_or_else(|| {
                corrupt_row(&event.id, "stored failure carries no structured error")
            })?,
            &event.id,
        )?,
    ))
}

fn compaction_ended(
    session: WireId<grapt_types::SessionId>,
    event: &DecodedEvent,
) -> Result<CompactionEndedData, CapturePageError> {
    Ok(CompactionEndedData::new(
        session,
        stored_compaction_reason(event, &event.id)?,
        event
            .data
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| corrupt_row(&event.id, "stored compaction carries no text"))?
            .to_owned(),
        Utf16Text::try_new(
            event
                .data
                .get("recent")
                .and_then(Value::as_str)
                .ok_or_else(|| corrupt_row(&event.id, "stored compaction carries no recent value"))?
                .encode_utf16()
                .collect(),
        )
        .map_err(|detail| corrupt_row(&event.id, detail))?,
    ))
}

/// An assistant opening with no executor-captured selection cannot be
/// projected.
fn step_started(
    kind: &str,
    envelope: Envelope,
    session: WireId<grapt_types::SessionId>,
    event: &DecodedEvent,
) -> Result<Option<DogfoodEvent>, CapturePageError> {
    let fact = if kind == "session.assistant-message.opened.2" {
        grapt_store::event::session_message::decode_opened_v2(&event.data)
    } else {
        grapt_store::event::session_message::decode_opened(&event.data)
    }
    .map_err(|error| corrupt_row(&event.id, error.to_string()))?;
    let Some(selection) = fact.selection() else {
        return Ok(None);
    };
    let assistant_message = WireId::parse(fact.message().as_str().to_owned()).ok_or_else(|| {
        corrupt_row(
            &event.id,
            "stored assistant message identity is not a wire identity",
        )
    })?;
    let agent = WireId::parse(selection.agent().as_str().to_owned())
        .ok_or_else(|| corrupt_row(&event.id, "stored agent identity is not a wire identity"))?;
    let mut model_ref = serde_json::json!({
        "id": selection.model().as_str(),
        "providerID": selection.provider().as_str(),
    });
    if let Some(variant) = selection
        .variant()
        .filter(|variant| variant.as_str() != "default")
    {
        model_ref["variant"] = serde_json::json!(variant.as_str());
    }
    Ok(Some(DogfoodEvent::StepStarted(envelope.wrap(
        StepStartedData::new(
            session,
            assistant_message,
            agent,
            decode_row(model_ref, &event.id)?,
        ),
    ))))
}

/// The optional execution identity a stored execution row carries, as its
/// wire form. A present value that is not a wire identity is corruption,
/// never a silent None.
fn stored_execution(
    event: &DecodedEvent,
    id: &EventId,
) -> Result<Option<WireId<ExecutionId>>, CapturePageError> {
    event
        .data
        .get("executionID")
        .and_then(Value::as_str)
        .map(|raw| {
            WireId::parse(raw.to_owned())
                .ok_or_else(|| corrupt_row(id, "stored execution identity is not a wire identity"))
        })
        .transpose()
}

/// The stored interruption reason, matched to the wire vocabulary: the
/// enum is serialize-only, so the durable string is the decode surface.
fn stored_interrupt_reason(
    event: &DecodedEvent,
    id: &EventId,
) -> Result<InterruptReason, CapturePageError> {
    match event.data.get("reason").and_then(Value::as_str) {
        Some("user") => Ok(InterruptReason::User),
        Some("shutdown") => Ok(InterruptReason::Shutdown),
        Some("serve-window-expired") => Ok(InterruptReason::ServeWindowExpired),
        Some("superseded") => Ok(InterruptReason::Superseded),
        Some("time-limit") => Ok(InterruptReason::TimeLimit),
        _ => Err(corrupt_row(
            id,
            "stored interruption reason is not a wire reason",
        )),
    }
}

/// The stored compaction reason, matched to the wire vocabulary: the
/// enum is serialize-only, so the durable string is the decode surface.
fn stored_compaction_reason(
    event: &DecodedEvent,
    id: &EventId,
) -> Result<CompactionReason, CapturePageError> {
    match event.data.get("reason").and_then(Value::as_str) {
        Some("auto") => Ok(CompactionReason::Auto),
        Some("manual") => Ok(CompactionReason::Manual),
        _ => Err(corrupt_row(
            id,
            "stored compaction reason is not a wire reason",
        )),
    }
}

fn skip_row(coordinate: CaptureCoordinate, kind: &str) -> CapturePageRow {
    CapturePageRow::Skipped {
        coordinate,
        kind: bounded_detail(kind),
    }
}

/// Fixed literals this module itself emits: they are known to fit the wire
/// bound, so a refusal here is a defect in this file, not in the data.
fn bounded(raw: &str) -> DtoString {
    match DtoString::try_new(raw) {
        Ok(value) => value,
        Err(_) => unreachable!("fixed capture literal exceeded its wire bound"),
    }
}

/// Data-derived diagnostic text (a decode refusal on a stored payload of up
/// to eight MiB) is bounded before it becomes wire DTO text: the wire bound
/// is law, and a refused page must never panic because the refusal was long.
fn bounded_detail(raw: &str) -> DtoString {
    const DETAIL_BOUND: usize = 64_000;
    let cut = raw
        .char_indices()
        .find(|(index, _)| *index >= DETAIL_BOUND)
        .map_or(raw.len(), |(index, _)| index);
    bounded(&raw[..cut])
}

fn corrupt_row(id: &EventId, detail: impl Into<String>) -> CapturePageError {
    CapturePageError::CorruptRow {
        id: bounded(id.as_str()),
        detail: bounded_detail(&detail.into()),
    }
}
