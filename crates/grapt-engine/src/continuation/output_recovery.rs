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
        let truncated = if let Some(predecessor) = predecessor {
            matches!(
                predecessor.terminal,
                Some(grapt_session::StepTerminal::Ended {
                    completion: ProviderCompletionDisposition::Truncated
                })
            )
            .then(|| {
                let reasoning_only = kinds_are_reasoning_only(
                    predecessor
                        .content
                        .as_ref()
                        .into_iter()
                        .flat_map(|content| content.items())
                        .map(|held| held.item.kind()),
                );
                (predecessor.opened_at_seq, reasoning_only)
            })
        } else {
            // Compaction may have summarized the truncated response. Its durable
            // facts still prove both truncation and whether visible text/tools
            // were emitted, preserving the exact cue across compaction.
            truncated_before(inbox.store(), session, previous, message.opened_at_seq)?
        };
        let Some((opening, reasoning_only)) = truncated else {
            continue;
        };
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
            cues.push((
                seq,
                if reasoning_only {
                    reasoning_only_cue_item()
                } else {
                    cue_item()
                },
            ));
        }
    }
    Ok(cues)
}

fn truncated_before(
    store: &EventStore,
    session: &SessionId,
    step: StepNumber,
    before: u64,
) -> Result<Option<(u64, bool)>, OutputRecoveryError> {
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
    let mut opening: Option<(u64, grapt_types::MessageId)> = None;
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
            opening = Some((seq, fact.message().clone()));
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
        let (opening_seq, message_id) = opening.ok_or(OutputRecoveryError::MissingOpening)?;
        let reasoning_only = message_content_is_reasoning_only(
            store,
            session,
            &visible,
            &message_id,
            opening_seq,
            before,
        )?;
        Ok(Some((opening_seq, reasoning_only)))
    } else {
        Ok(None)
    }
}

fn message_content_is_reasoning_only(
    store: &EventStore,
    session: &SessionId,
    visible: &str,
    message: &grapt_types::MessageId,
    after: u64,
    before: u64,
) -> Result<bool, OutputRecoveryError> {
    let mut query = store
        .connection()
        .prepare(&format!(
            "SELECT CASE WHEN length(CAST(e.data AS BLOB)) <= 16384 THEN e.data ELSE NULL END
         FROM event e WHERE e.aggregate_family='session' AND e.aggregate_id=?1 AND {visible}
         AND e.type = 'session.content.appended.1'
         AND e.seq > ?3 AND e.seq < ?4
         AND CASE WHEN json_valid(e.data)=0 THEN 1
                  ELSE json_extract(e.data,'$.message')=?2 END
         ORDER BY e.seq"
        ))
        .map_err(OutputRecoveryError::Sqlite)?;
    let mut cursor = query
        .query((
            session.as_str(),
            message.as_str(),
            i64::try_from(after).map_err(OutputRecoveryError::PositionOutOfRange)?,
            i64::try_from(before).map_err(OutputRecoveryError::PositionOutOfRange)?,
        ))
        .map_err(OutputRecoveryError::Sqlite)?;
    while let Some(row) = cursor.next().map_err(OutputRecoveryError::Sqlite)? {
        let raw: Option<String> = row.get(0).map_err(OutputRecoveryError::Sqlite)?;
        let value = serde_json::from_str(&raw.ok_or(OutputRecoveryError::PredecessorTooLarge)?)
            .map_err(OutputRecoveryError::InvalidJson)?;
        let fact = grapt_store::event::session_message::decode_appended(&value)
            .map_err(OutputRecoveryError::CorruptOpening)?;
        if fact.message() == message && !kind_is_non_progress(fact.item().kind()) {
            return Ok(false);
        }
    }
    Ok(true)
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
            "SELECT type, seq, CASE WHEN length(CAST(data AS BLOB))<=?4 THEN data ELSE NULL END
         FROM event WHERE aggregate_family='session' AND aggregate_id=?1
         AND type IN ('session.request.cache.1', 'session.request.cache.2') AND seq<?3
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
        let kind: String = row.get(0).map_err(OutputRecoveryError::Sqlite)?;
        let version = match kind.as_str() {
            "session.request.cache.1" => 1,
            "session.request.cache.2" => 2,
            _ => 0,
        };
        let seq = u64::try_from(row.get::<_, i64>(1).map_err(OutputRecoveryError::Sqlite)?)
            .map_err(OutputRecoveryError::NegativeRequestPosition)?;
        let raw: Option<String> = row.get(2).map_err(OutputRecoveryError::Sqlite)?;
        let value = serde_json::from_str(&raw.ok_or(OutputRecoveryError::ReservationTooLarge)?)
            .map_err(OutputRecoveryError::InvalidJson)?;
        let fact = grapt_store::event::request_cache::decode_versioned(version, &value)?.fact;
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

/// Cue for a `Length` truncation that produced only private reasoning: no
/// visible text and no tool calls. It never replays thought text, and asks
/// for one concrete action instead of more planning.
pub fn reasoning_only_cue_item() -> CodexInputItem {
    CodexInputItem::Message(grapt_provider::InputMessage {
        role: grapt_provider::MessageRole::User,
        content: "[Reasoning-only output limit recovery] Your previous response reached \
            the output token limit while producing only private reasoning: no visible \
            answer text and no tool calls were completed. Do not repeat private reasoning \
            as a user message. Take one small concrete step now: answer briefly, or call \
            a tool directly with the next needed action. If a newer user message follows \
            this note, answer that instead. Do not repeat completed tool effects."
            .to_owned(),
    })
}

/// Whether a single durable content item carries no visible progress.
/// `Opaque` stores provider replay state (such as Gemini thought signatures)
/// alongside reasoning blocks, never visible answer text or tool calls.
fn kind_is_non_progress(kind: &grapt_types::ContentKind) -> bool {
    matches!(
        kind,
        grapt_types::ContentKind::Reasoning | grapt_types::ContentKind::Opaque
    )
}

/// Whether content kinds carry no visible progress: only `Reasoning` / `Opaque`
/// replay items (or none at all). Assistant text and tool calls count as
/// progress, so their truncations keep the generic continuation cue.
fn kinds_are_reasoning_only<'a>(
    mut kinds: impl Iterator<Item = &'a grapt_types::ContentKind>,
) -> bool {
    kinds.all(kind_is_non_progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_provider::{CodexInputItem, MessageRole};
    use grapt_types::ContentKind;

    fn cue_text(item: &CodexInputItem) -> Option<&str> {
        match item {
            CodexInputItem::Message(message) if message.role == MessageRole::User => {
                Some(&message.content)
            }
            _ => None,
        }
    }

    #[test]
    fn reasoning_only_cue_is_distinct_and_asks_for_one_concrete_step() {
        let reasoning_cue = reasoning_only_cue_item();
        let generic_cue = cue_item();
        let text = cue_text(&reasoning_cue).unwrap_or("");
        assert_ne!(text, cue_text(&generic_cue).unwrap_or(""));
        assert!(!text.is_empty());
        assert!(text.contains("only private reasoning"));
        assert!(text.contains("no visible"));
        assert!(text.contains("one small concrete step"));
        assert!(text.contains("call a tool directly"));
        assert!(text.contains("Do not repeat completed tool effects"));
        assert!(!text.contains("Continue from exactly where it stopped"));
    }

    #[test]
    fn only_reasoning_opaque_or_empty_kinds_are_reasoning_only() -> Result<(), String> {
        assert!(kinds_are_reasoning_only([ContentKind::Reasoning].iter()));
        assert!(kinds_are_reasoning_only(
            [ContentKind::Reasoning, ContentKind::Opaque].iter()
        ));
        assert!(kinds_are_reasoning_only([ContentKind::Opaque].iter()));
        assert!(kinds_are_reasoning_only(std::iter::empty()));
        assert!(!kinds_are_reasoning_only([ContentKind::Text].iter()));
        assert!(!kinds_are_reasoning_only(
            [
                ContentKind::Reasoning,
                ContentKind::Opaque,
                ContentKind::Text
            ]
            .iter()
        ));
        let tool_call = grapt_types::ToolCallId::new("call_1").ok_or("tool call id")?;
        assert!(!kinds_are_reasoning_only(
            [
                ContentKind::Reasoning,
                ContentKind::Tool { call: tool_call }
            ]
            .iter()
        ));
        Ok(())
    }

    #[test]
    fn issuing_position_anchors_retry_on_request_cache_v2_reservation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use grapt_store::event::request_cache::{self, RequestCacheFact, RequestCacheFactV2};
        use grapt_store::{AggregateId, AppendInput};
        use grapt_types::request_cache::PrefixBoundaryReason;
        use grapt_types::{
            ArtifactDigest, ArtifactId, ArtifactRef, CaptureDisposition, ContentOrdinal,
            EventVersion, NormalizedContentItem, PhysicalAttemptId, StepNumber,
        };

        let dir = tempfile::tempdir()?;
        let mut store = EventStore::open(&dir.path().join("database.sqlite3"), "or-v2-test")?;
        let session: SessionId = "ses_or_v2".parse()?;
        store.elect_writer(&AggregateId::Session(session.clone()))?;
        let writer = store.fencing_token(&AggregateId::Session(session.clone()))?;
        let attempt = PhysicalAttemptId::new("pat_retry_v2").ok_or("attempt")?;
        let step = StepNumber::new(1).ok_or("step")?;
        let v2 = RequestCacheFactV2 {
            fact: RequestCacheFact {
                attempt: attempt.clone(),
                step,
                fingerprint: None,
            },
            boundary_reason: Some(PrefixBoundaryReason::RetryFallback),
            wire_bytes: Some(512),
            stable_prefix_bytes: Some(256),
            compiler_mode: None,
        };
        let item = NormalizedContentItem::new(
            ContentOrdinal::FIRST,
            ContentKind::Text,
            ArtifactRef::new(
                ArtifactId::new("art_or_v2").ok_or("art")?,
                4,
                ArtifactDigest::new("a".repeat(64)).ok_or("digest")?,
            ),
        );
        let opened = grapt_store::event::session_message::AssistantMessageOpenedFact::new(
            attempt,
            step,
            "msg_or_v2".parse()?,
        );
        let appended = grapt_store::event::session_message::ContentAppendedFact::new(
            "msg_or_v2".parse()?,
            item,
            CaptureDisposition::Complete,
        )?;
        let tx = store.governed_transaction()?;
        EventStore::append_within(
            &tx,
            AppendInput {
                id: &"evt_rc_v2".parse()?,
                aggregate: AggregateId::Session(session.clone()),
                writer,
                kind_name: request_cache::KIND,
                version: EventVersion::new(2).ok_or("ver")?,
                created_ms: 100,
                data: &request_cache::encode_v2(&v2),
            },
            &mut [],
        )?;
        grapt_store::session_message::record_opened(
            &tx,
            &session,
            &"evt_open_v2".parse()?,
            writer,
            101,
            &opened,
            &mut [],
        )?;
        grapt_store::session_message::record_appended(
            &tx,
            &session,
            &"evt_app_v2".parse()?,
            writer,
            102,
            &appended,
            &mut [],
        )?;
        tx.commit()?.discard();

        let history = grapt_session::SessionHistoryStore::over(&store).fold(&session)?;
        let messages = history.messages()?;
        let msg = messages.first().ok_or("message missing")?;
        let pos = issuing_position(&store, &session, msg)?;
        assert_eq!(pos, 0, "must anchor to seq 0 session.request.cache.2 row");
        Ok(())
    }
}
