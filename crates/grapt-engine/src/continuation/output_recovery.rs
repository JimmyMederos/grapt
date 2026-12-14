// Copyright 2023-2026 SpaceXAI. Apache-2.0.
// Modified by Grapt: derive historical advisories from existing durable facts.
//! Reconstruct recovery advisories from the Steps that actually consumed them.
//! The cue is request context, never a synthetic human admission.
use std::collections::HashMap;

use grapt_provider::CodexInputItem;
use grapt_session::history::AssistantMessage;
use grapt_session::inbox::Inbox;
use grapt_store::write::EventStore;
use grapt_types::SessionId;
use grapt_types::{EventSeq, ProviderCompletionDisposition, StepNumber};

pub fn rows<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    session: &SessionId,
    messages: &[AssistantMessage],
    from: Option<EventSeq>,
    ceiling: u64,
) -> Result<Vec<(u64, CodexInputItem)>, OutputRecoveryError> {
    let by_step: HashMap<_, _> = messages
        .iter()
        .map(|message| (message.step, message))
        .collect();
    let mut cues = Vec::new();
    for message in messages.iter().filter(|message| {
        message.opened_at_seq < ceiling
            && message
                .content
                .as_ref()
                .is_some_and(|content| !content.items().is_empty())
    }) {
        let Some(previous) = message
            .step
            .value()
            .checked_sub(1)
            .and_then(StepNumber::new)
        else {
            continue;
        };
        let predecessor = by_step.get(&previous);
        let opening = if let Some(predecessor) = predecessor {
            matches!(
                predecessor.terminal,
                Some(grapt_session::StepTerminal::Ended {
                    completion: ProviderCompletionDisposition::Truncated
                })
            )
            .then_some(predecessor.opened_at_seq)
        } else {
            // Compaction may have summarized the truncated response. Its facts
            // still prove why the retained response received the recovery cue.
            truncated_before(inbox.store(), session, previous, message.opened_at_seq)?
        };
        let Some(opening) = opening else { continue };
        let before = inbox.promoted_input_before(session, EventSeq::new(opening))?;
        let issuing = inbox.promoted_input_before(session, EventSeq::new(message.opened_at_seq))?;
        let restarted = grapt_store::session_event_queries::bounds::execution_started_between(
            inbox.store(),
            session,
            grapt_types::EventSeq::new(opening),
            grapt_types::EventSeq::new(message.opened_at_seq),
        )?;
        if before.is_none() || before != issuing || restarted {
            // A newer human promotion or execution clears automatic recovery.
            // Neither may acquire a cue merely because its predecessor truncated.
            continue;
        }
        let seq = issuing_position(inbox.store(), session, message)?;
        if from.is_none_or(|from| seq >= from.value()) {
            cues.push((seq, cue_item()));
        }
    }
    Ok(cues)
}

fn truncated_before(
    store: &EventStore,
    session: &SessionId,
    step: StepNumber,
    before: u64,
) -> Result<Option<u64>, OutputRecoveryError> {
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(store.connection(), session)
            .map_err(OutputRecoveryError::UnreadableVisibility)?
            .sql("e.seq");
    let mut query = store.connection().prepare(&format!(
        "SELECT e.seq, e.type, CASE WHEN length(CAST(e.data AS BLOB)) <= 4096 THEN e.data ELSE NULL END
         FROM event e WHERE e.aggregate_family='session' AND e.aggregate_id=?1 AND {visible}
         AND e.type IN ('session.step.ended.2','session.step.ended.3',
                       'session.assistant-message.opened.1','session.assistant-message.opened.2')
         AND e.seq < ?3 AND CASE WHEN json_valid(e.data)=0 THEN 1
                  WHEN json_type(e.data,'$.step') IS NOT 'integer' THEN 1
                  ELSE json_extract(e.data,'$.step')=?2 END ORDER BY e.seq LIMIT 3"
    )).map_err(OutputRecoveryError::Sqlite)?;
    let mut cursor = query
        .query((
            session.as_str(),
            step.value(),
            i64::try_from(before).map_err(OutputRecoveryError::PositionOutOfRange)?,
        ))
        .map_err(OutputRecoveryError::Sqlite)?;
    let mut opening = None;
    let mut completion = None;
    while let Some(row) = cursor.next().map_err(OutputRecoveryError::Sqlite)? {
        let seq = u64::try_from(row.get::<_, i64>(0).map_err(OutputRecoveryError::Sqlite)?)
            .map_err(OutputRecoveryError::NegativePredecessorPosition)?;
        let kind: String = row.get(1).map_err(OutputRecoveryError::Sqlite)?;
        let raw: Option<String> = row.get(2).map_err(OutputRecoveryError::Sqlite)?;
        let value = serde_json::from_str(&raw.ok_or(OutputRecoveryError::PredecessorTooLarge)?)
            .map_err(OutputRecoveryError::InvalidJson)?;
        if kind.starts_with("session.assistant-message.opened.") {
            if opening.is_some() {
                return Err(OutputRecoveryError::DuplicateOpenings);
            }
            let fact = if kind.ends_with(".2") {
                grapt_store::event::session_message::decode_opened_v2(&value)
            } else {
                grapt_store::event::session_message::decode_opened(&value)
            }
            .map_err(OutputRecoveryError::CorruptOpening)?;
            if fact.step() != step {
                return Err(OutputRecoveryError::ForeignOpening);
            }
            opening = Some(seq);
        } else {
            if completion.is_some() {
                return Err(OutputRecoveryError::DuplicateTerminals);
            }
            let fact = if kind == "session.step.ended.3" {
                *grapt_store::event::session_step_observed::decode_ended(&value)
                    .map_err(OutputRecoveryError::CorruptObservedTerminal)?
                    .fact()
            } else {
                grapt_store::event::session_step_ended::decode(&value)
                    .map_err(OutputRecoveryError::CorruptTerminal)?
            };
            if fact.step() != step {
                return Err(OutputRecoveryError::ForeignPredecessor);
            }
            completion = Some(fact.completion());
        }
    }
    if completion == Some(ProviderCompletionDisposition::Truncated) {
        Ok(Some(opening.ok_or(OutputRecoveryError::MissingOpening)?))
    } else {
        Ok(None)
    }
}

fn issuing_position(
    store: &EventStore,
    session: &SessionId,
    message: &AssistantMessage,
) -> Result<u64, OutputRecoveryError> {
    // A pre-visibility retry can reuse an earlier message opening. Anchor the
    // cue to the attempt that actually supplied its content, before that
    // request's captured mail, rather than to the discarded attempt's prefix.
    let before = message
        .content
        .as_ref()
        .into_iter()
        .flat_map(|content| content.items())
        .filter_map(|item| item.committed.as_ref().map(|position| position.seq))
        .min()
        .ok_or(OutputRecoveryError::MissingContent)?;
    let mut query = store
        .connection()
        .prepare(
            "SELECT seq, CASE WHEN length(CAST(data AS BLOB))<=?4 THEN data ELSE NULL END
         FROM event WHERE aggregate_family='session' AND aggregate_id=?1
         AND type='session.request.cache.1' AND seq<?3
         AND CASE WHEN json_valid(data)=0 THEN 1
                  WHEN json_type(data,'$.attempt') IS NOT 'text' THEN 1
                  ELSE json_extract(data,'$.attempt')=?2 END ORDER BY seq LIMIT 2",
        )
        .map_err(OutputRecoveryError::Sqlite)?;
    let mut cursor = query
        .query((
            session.as_str(),
            message.usage_attempt.as_str(),
            i64::try_from(before).map_err(OutputRecoveryError::PositionOutOfRange)?,
            i64::try_from(grapt_store::event::request_cache::MAX_RECORD_BYTES)
                .map_err(OutputRecoveryError::RequestCodecBoundOutOfRange)?,
        ))
        .map_err(OutputRecoveryError::Sqlite)?;
    let mut found = None;
    while let Some(row) = cursor.next().map_err(OutputRecoveryError::Sqlite)? {
        if found.is_some() {
            return Err(OutputRecoveryError::DuplicateReservations);
        }
        let seq = u64::try_from(row.get::<_, i64>(0).map_err(OutputRecoveryError::Sqlite)?)
            .map_err(OutputRecoveryError::NegativeRequestPosition)?;
        let raw: Option<String> = row.get(1).map_err(OutputRecoveryError::Sqlite)?;
        let value = serde_json::from_str(&raw.ok_or(OutputRecoveryError::ReservationTooLarge)?)
            .map_err(OutputRecoveryError::InvalidJson)?;
        let fact = grapt_store::event::request_cache::decode(&value)?;
        if fact.attempt != message.usage_attempt || fact.step != message.step {
            return Err(OutputRecoveryError::ForeignReservation);
        }
        found = Some(seq);
    }
    // Legacy histories and direct owner fixtures predate request fingerprints.
    Ok(found.unwrap_or(message.opened_at_seq))
}

#[derive(Debug, thiserror::Error)]
pub enum OutputRecoveryError {
    #[error("{0}")]
    UnreadableInput(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    QueryFailed(#[from] grapt_store::session_event_queries::SessionQueryError),
    #[error("{0}")]
    MalformedReservation(#[from] grapt_store::event::request_cache::RequestCacheDecodeError),
    #[error("{0}")]
    UnreadableVisibility(#[source] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    InvalidJson(#[source] serde_json::Error),
    #[error("{0}")]
    CorruptOpening(#[source] grapt_store::event::session_message::PayloadError),
    #[error("{0}")]
    CorruptObservedTerminal(#[source] grapt_store::event::session_step_observed::PayloadError),
    #[error("{0}")]
    CorruptTerminal(#[source] grapt_store::event::session_step_ended::PayloadError),
    #[error("{0}")]
    Sqlite(#[source] rusqlite::Error),
    #[error("response position exceeds SQLite range")]
    PositionOutOfRange(#[source] std::num::TryFromIntError),
    #[error("negative recovery predecessor position")]
    NegativePredecessorPosition(#[source] std::num::TryFromIntError),
    #[error("request codec bound")]
    RequestCodecBoundOutOfRange(#[source] std::num::TryFromIntError),
    #[error("negative recovery request position")]
    NegativeRequestPosition(#[source] std::num::TryFromIntError),
    #[error("recovery predecessor exceeds codec bound")]
    PredecessorTooLarge,
    #[error("recovery predecessor has duplicate openings")]
    DuplicateOpenings,
    #[error("recovery opening names another Step")]
    ForeignOpening,
    #[error("recovery predecessor has duplicate terminals")]
    DuplicateTerminals,
    #[error("recovery predecessor names another Step")]
    ForeignPredecessor,
    #[error("truncated recovery predecessor has no opening")]
    MissingOpening,
    #[error("recovery response has no committed content")]
    MissingContent,
    #[error("recovery response has duplicate request reservations")]
    DuplicateReservations,
    #[error("recovery request exceeds codec bound")]
    ReservationTooLarge,
    #[error("recovery reservation names another response")]
    ForeignReservation,
}

pub fn cue_item() -> CodexInputItem {
    CodexInputItem::Message(grapt_provider::InputMessage {
        role: grapt_provider::MessageRole::User,
        content: "[Output limit recovery] Your previous response reached the output token \
            limit and was cut off. Continue from exactly where it stopped. If a newer \
            user message follows this note, answer that instead. Do not repeat completed \
            tool effects."
            .to_owned(),
    })
}
