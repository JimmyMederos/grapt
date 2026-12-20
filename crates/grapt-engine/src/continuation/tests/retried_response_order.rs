//! A retried Step reuses its message opening: the response must still group
//! with the content that actually supplied it, not with the reused opening.
use super::*;
use grapt_store::event::session_message::{
    self, AssistantMessageOpenedFact, ContentAppendedFact, ContentBlockKind, ContentBlockOpenedFact,
};
use grapt_types::{
    ArtifactRef, CaptureDisposition, ContentKind, ContentOrdinal, MessageId, NormalizedContentItem,
};

const RETRY_MESSAGE: &str = "msg_retried_response";

fn reference(fixture: &Fixture, text: &str) -> Result<ArtifactRef, String> {
    super::capture(fixture.artifacts()?, text)
}

/// Write one row exactly as the durable log would hold it, then move the
/// aggregate cursor up to it so the real writer's next row follows. The
/// positions are fabricated so a retry's opening and the content that replaced
/// it sit at different sequences; a pre-visibility retry leaves that shape.
fn raw_event(
    fixture: &Fixture,
    seq: i64,
    kind: &str,
    data: &serde_json::Value,
) -> Result<(), String> {
    let conn = super::raw_conn(fixture)?;
    conn.execute(
        "INSERT INTO event (id, aggregate_family, aggregate_id, seq, created, type, data, writer_epoch)
         VALUES (?1, 'session', ?2, ?3, 1_788_220_800_001, ?4, ?5, 1)",
        rusqlite::params![
            format!("evt_retry_{seq}"),
            fixture.session.as_str(),
            seq,
            kind,
            data.to_string()
        ],
    )
    .map_err(|error| error.to_string())?;
    conn.execute(
        "UPDATE event_sequence SET seq = max(seq, ?2)
         WHERE aggregate_family = 'session' AND aggregate_id = ?1",
        rusqlite::params![fixture.session.as_str(), seq],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

#[test]
fn a_retried_response_groups_with_the_content_that_supplied_it() -> Result<(), String> {
    let fixture = Fixture::new("retried-response-order")?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &fixture.input,
        "inspect",
    )?;
    // The message opens under one attempt at 10 ...
    let message: MessageId = RETRY_MESSAGE
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    let opener = PhysicalAttemptId::new("pat_retry_opener").ok_or("opener")?;
    raw_event(
        &fixture,
        10,
        "session.assistant-message.opened.1",
        &session_message::encode_opened(&AssistantMessageOpenedFact::new(
            opener,
            StepNumber::new(1).ok_or("step")?,
            message.clone(),
        )),
    )?;
    // ... a user input follows the reused opening at 11 ...
    let next: MessageId = "msg_after_reused_opening"
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    promote_test_input(fixture.inbox()?, &fixture.session, &next, "next input")?;
    // ... and only at 30 does a later attempt supply the visible text.
    let supplier = PhysicalAttemptId::new("pat_retry_supplier").ok_or("supplier")?;
    raw_event(
        &fixture,
        30,
        "session.content-block.opened.1",
        &session_message::encode_block_opened(&ContentBlockOpenedFact::new(
            supplier,
            message.clone(),
            0,
            ContentBlockKind::Text,
        )),
    )?;
    let item = NormalizedContentItem::new(
        ContentOrdinal::new(0),
        ContentKind::Text,
        reference(&fixture, "retry text")?,
    );
    raw_event(
        &fixture,
        31,
        "session.content.appended.1",
        &session_message::encode_appended(
            &ContentAppendedFact::new(message, item, CaptureDisposition::Complete)
                .map_err(|error| error.to_string())?,
        ),
    )?;

    let context = fixture
        .continuation(next)?
        .request_context("next input", false, None, true)?;
    let rendered: Vec<_> = context
        .into_positioned_input()
        .iter()
        .map(|(_, item)| match item {
            CodexInputItem::AssistantResponseStart => "response".to_owned(),
            CodexInputItem::Message(message) => format!("{:?}:{}", message.role, message.content),
            other => format!("other:{other:?}"),
        })
        .collect();
    assert_eq!(
        rendered,
        [
            "User:inspect",
            "User:next input",
            "response",
            "Assistant:retry text",
        ],
        "the retried response was grouped at its reused opening"
    );
    Ok(())
}

fn seed_signed_thought_step1(fixture: &Fixture) -> Result<(), String> {
    let step1_msg: MessageId = "msg_signed_thought_step1"
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    let step1_attempt = PhysicalAttemptId::new("pat_signed_1").ok_or("pat1")?;
    raw_event(
        fixture,
        10,
        "session.assistant-message.opened.1",
        &session_message::encode_opened(&AssistantMessageOpenedFact::new(
            step1_attempt,
            StepNumber::new(1).ok_or("step1")?,
            step1_msg.clone(),
        )),
    )?;
    for (seq, ord, kind, text) in [
        (11, 0, ContentKind::Reasoning, "private thought"),
        (12, 1, ContentKind::Opaque, "gemini-thought-signature"),
    ] {
        let item =
            NormalizedContentItem::new(ContentOrdinal::new(ord), kind, reference(fixture, text)?);
        raw_event(
            fixture,
            seq,
            "session.content.appended.1",
            &session_message::encode_appended(
                &ContentAppendedFact::new(step1_msg.clone(), item, CaptureDisposition::Complete)
                    .map_err(|e| e.to_string())?,
            ),
        )?;
    }
    raw_event(
        fixture,
        13,
        "session.step.ended.2",
        &grapt_store::event::session_step_ended::encode(
            &grapt_store::event::session_step_ended::StepEndedFact::new(
                StepNumber::new(1).ok_or("step1")?,
                grapt_types::ProviderCompletionDisposition::Truncated,
            ),
        ),
    )
}

#[test]
fn signed_thought_truncation_replays_identical_cue_before_and_after_compaction(
) -> Result<(), String> {
    let fixture = Fixture::new("signed-thought-cue-replay")?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &fixture.input,
        "solve carefully",
    )?;
    seed_signed_thought_step1(&fixture)?;

    let step2_msg: MessageId = "msg_signed_thought_step2"
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    let step2_attempt = PhysicalAttemptId::new("pat_signed_2").ok_or("pat2")?;
    raw_event(
        &fixture,
        20,
        "session.assistant-message.opened.1",
        &session_message::encode_opened(&AssistantMessageOpenedFact::new(
            step2_attempt,
            StepNumber::new(2).ok_or("step2")?,
            step2_msg.clone(),
        )),
    )?;
    let answer_item = NormalizedContentItem::new(
        ContentOrdinal::new(0),
        ContentKind::Text,
        reference(&fixture, "done")?,
    );
    raw_event(
        &fixture,
        21,
        "session.content.appended.1",
        &session_message::encode_appended(
            &ContentAppendedFact::new(step2_msg, answer_item, CaptureDisposition::Complete)
                .map_err(|e| e.to_string())?,
        ),
    )?;

    let store =
        EventStore::open(&fixture.database, "d2a-continuation").map_err(|e| e.to_string())?;
    let inbox = grapt_session::inbox::Inbox::new(store).map_err(|e| e.to_string())?;
    let full_history = SessionHistoryStore::over(inbox.store())
        .fold(&fixture.session)
        .map_err(|e| e.to_string())?
        .messages()
        .map_err(|e| e.to_string())?
        .to_vec();
    let live_cue = crate::continuation::output_recovery::reasoning_only_cue_item();
    let full_cues = crate::continuation::output_recovery::rows(
        &inbox,
        &fixture.session,
        &full_history,
        None,
        100,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(full_cues.len(), 1);
    assert_eq!(full_cues[0].1, live_cue);

    let compacted_only_step2: Vec<_> = full_history
        .into_iter()
        .filter(|m| m.step.value() == 2)
        .collect();
    let compacted_cues = crate::continuation::output_recovery::rows(
        &inbox,
        &fixture.session,
        &compacted_only_step2,
        None,
        100,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(compacted_cues, full_cues);
    Ok(())
}
