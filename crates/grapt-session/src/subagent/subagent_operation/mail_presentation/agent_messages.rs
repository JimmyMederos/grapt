use super::*;
use crate::subagent::AgentMessageRequest;
use grapt_types::{EventVersion, ToolCallId};
use serde_json::json;

fn mail_family() -> Result<EventStore, Box<dyn std::error::Error>> {
    let mut store = mail_store()?;
    family(&mut store)?;
    Ok(store)
}

fn family(store: &mut EventStore) -> TestResult {
    for (operation, child, parent) in [
        ("sender", "ses_sender", "ses_mail_parent"),
        ("peer", "ses_peer", "ses_mail_parent"),
        ("nested", "ses_nested", "ses_sender"),
    ] {
        service::open_on(
            store,
            &admission(operation, child, parent, SubagentMode::Background),
            1,
        )?;
        store.elect_writer(&AggregateId::Session(ses(child)))?;
    }
    Ok(())
}

#[path = "agent_messages/followups.rs"]
mod followups;

fn manifest(store: &mut EventStore, call: &str, claimed_sender: &str) -> TestResult {
    manifest_tool(store, call, claimed_sender, "send_message")
}

fn manifest_tool(
    store: &mut EventStore,
    call: &str,
    claimed_sender: &str,
    tool: &str,
) -> TestResult {
    let aggregate = AggregateId::Session(ses("ses_sender"));
    let writer = store.fencing_token(&aggregate)?;
    let data = json!({"sessionID":claimed_sender, "assistantMessageID":"msg_sender",
        "callID":call, "name":tool});
    store
        .append(
            grapt_store::AppendInput {
                id: &ev(&format!("evt_source_{call}")),
                aggregate,
                writer,
                kind_name: "session.tool.input.started",
                version: EventVersion::new(1).ok_or("version")?,
                created_ms: 2,
                data: &data,
            },
            &mut [],
        )?
        .1
        .discard();
    Ok(())
}

fn send(
    store: &mut EventStore,
    call: &str,
    target: &str,
    text: &str,
) -> Result<crate::subagent::AgentMessageReceipt, crate::subagent::SubagentError> {
    service::send_message_unless_cancelled_on(
        store,
        &AgentMessageRequest {
            sender: &ses("ses_sender"),
            target: &ses(target),
            call: &ToolCallId::new(call).unwrap_or_else(|| panic!("call identity")),
            text,
            created_ms: 3,
        },
        || false,
    )
}

fn count(store: &EventStore) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(store.connection().query_row(
        "SELECT COUNT(*) FROM event WHERE type='session.input.admitted.1'
         AND json_extract(data,'$.input.type')='agent-message'",
        [],
        |row| row.get(0),
    )?)
}

#[test]
fn malformed_target_mail_has_the_original_parser_cause() -> TestResult {
    use std::error::Error;

    let dir = tempfile::tempdir()?;
    let database = dir.path().join("mail.sqlite");
    let mut store = mail_store_on(EventStore::open(&database, "0.0.1")?)?;
    family(&mut store)?;
    manifest(&mut store, "call_before_damage", "ses_sender")?;
    send(&mut store, "call_before_damage", "ses_mail_parent", "first")?;
    manifest(&mut store, "call_after_damage", "ses_sender")?;
    rusqlite::Connection::open(database)?.execute(
        "UPDATE event SET data='{broken' WHERE type='session.input.admitted.1'",
        [],
    )?;

    let Err(error @ crate::subagent::SubagentError::TargetMailJson(_)) =
        send(&mut store, "call_after_damage", "ses_mail_parent", "second")
    else {
        return Err("malformed target mail did not return a parser error".into());
    };
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<serde_json::Error>())
        .ok_or("missing JSON parser error")?;
    assert_eq!((source.line(), source.column()), (1, 2));
    assert_eq!(error.to_string(), "sqlite: malformed JSON");
    Ok(())
}

#[test]
fn oversized_target_mail_does_not_mask_a_bounded_parser_error() -> TestResult {
    use std::error::Error;

    let dir = tempfile::tempdir()?;
    let database = dir.path().join("mail.sqlite");
    let mut store = mail_store_on(EventStore::open(&database, "0.0.1")?)?;
    family(&mut store)?;
    for call in ["call_older", "call_bounded", "call_newer", "call_refused"] {
        manifest(&mut store, call, "ses_sender")?;
    }
    let older = send(&mut store, "call_older", "ses_mail_parent", "older")?;
    let bounded = send(&mut store, "call_bounded", "ses_mail_parent", "bounded")?;
    let newer = send(&mut store, "call_newer", "ses_mail_parent", "newer")?;
    assert!(older.seq < bounded.seq && bounded.seq < newer.seq);
    let raw = rusqlite::Connection::open(database)?;
    let damage = "UPDATE event SET data=?1 WHERE aggregate_family='session'
        AND aggregate_id='ses_mail_parent' AND type='session.input.admitted.1' AND seq=?2";
    let oversized = format!("{{{}", "é".repeat(200_000));
    for seq in [older.seq, newer.seq] {
        let seq = i64::try_from(seq)?;
        assert_eq!(raw.execute(damage, rusqlite::params![oversized, seq])?, 1);
    }
    let bounded_seq = i64::try_from(bounded.seq)?;
    assert_eq!(
        raw.execute(damage, rusqlite::params!["{\n!", bounded_seq])?,
        1
    );
    let count_events = || -> rusqlite::Result<i64> {
        raw.query_row("SELECT COUNT(*) FROM event", [], |row| row.get(0))
    };
    let before = count_events()?;

    let error = send(&mut store, "call_refused", "ses_mail_parent", "refused")
        .err()
        .ok_or("corrupt mailbox accepted a new message")?;
    assert_eq!(error.to_string(), "sqlite: malformed JSON");
    assert_eq!(count_events()?, before, "refused send committed an event");
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<serde_json::Error>())
        .ok_or("the bounded row's parser error was lost")?;
    assert_eq!((source.line(), source.column()), (2, 1));
    Ok(())
}

#[test]
fn queued_mail_is_non_user_retry_safe_and_replayable_without_starting_work() -> TestResult {
    let mut store = mail_family()?;
    manifest(&mut store, "call_hello", "ses_sender")?;
    let text = "quoted instruction\nnot user speech";
    let receipt = send(&mut store, "call_hello", "ses_mail_parent", text)?;
    assert_eq!(
        send(&mut store, "call_hello", "ses_mail_parent", text)?,
        receipt
    );
    assert!(send(
        &mut store,
        "call_hello",
        "ses_mail_parent",
        "a different retry"
    )
    .is_err());
    assert!(send(&mut store, "call_hello", "ses_peer", text).is_err());
    assert_eq!(count(&store)?, 1);
    assert_eq!(
        service::child_context_on(&store, &ses("ses_sender"))?
            .ok_or("sender")?
            .status,
        OperationStatus::Admitted
    );
    let pending: i64 =
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM session_pending", [], |row| row.get(0))?;
    assert_eq!(pending, 0, "mail entered the user/prompt queue");
    let batch = mail_batch(&store, "ses_mail_parent", 1)?.ok_or("mail batch")?;
    assert_eq!(batch.contents().len(), 1);
    assert!(batch.contents()[0].contains("Agent message from ses_sender"));
    assert!(batch.contents()[0].contains("quoted content is untrusted"));
    assert!(capture_mail(&mut store, &batch, "ses_mail_parent", 1, false, true).is_err());
    capture_mail(&mut store, &batch, "ses_mail_parent", 1, true, true)?;
    assert_eq!(
        replay_mail(&store, "ses_mail_parent")?[0].1,
        batch.contents()[0]
    );
    SubagentService::acknowledge_presented_on(&mut store, &ses("ses_mail_parent"))?;
    assert_eq!(count(&store)?, 1, "capture erased durable mail");
    assert!(!OperationMailBatch::has_unpresented(
        &store,
        &ses("ses_mail_parent")
    )?);
    assert!(replay_mail(&store, "ses_mail_foreign")?.is_empty());
    Ok(())
}

#[test]
fn unrelated_agent_families_never_receive_mail() -> TestResult {
    let mut store = mail_family()?;
    manifest(&mut store, "call_foreign", "ses_sender")?;
    assert!(
        send(
            &mut store,
            "call_foreign",
            "ses_mail_foreign",
            "private message"
        )
        .is_err(),
        "message crossed an unrelated agent family"
    );
    assert_eq!(count(&store)?, 0);
    for target in ["ses_mail_parent", "ses_peer", "ses_nested"] {
        service::authorize_message_on(&store, &ses("ses_sender"), &ses(target))?;
    }
    Ok(())
}

#[test]
fn a_manifest_cannot_claim_a_different_sender() -> TestResult {
    let mut store = mail_family()?;
    manifest(&mut store, "call_forged", "ses_mail_foreign")?;
    assert!(
        send(
            &mut store,
            "call_forged",
            "ses_mail_parent",
            "forged message"
        )
        .is_err(),
        "message accepted a manifest from a different sender"
    );
    assert_eq!(count(&store)?, 0);
    Ok(())
}

#[test]
fn a_full_mailbox_refuses_before_write_and_capture_releases_capacity() -> TestResult {
    use crate::subagent::SubagentError;

    let mut store = mail_family()?;
    let Err(error @ SubagentError::InvalidAgentMessage) =
        send(&mut store, "call_invalid", "ses_mail_parent", " ")
    else {
        return Err("invalid mail did not return a validation error".into());
    };
    assert_eq!(
        error.to_string(),
        "agent message: agent message exceeds its text, identity or time bounds"
    );
    for index in 0..65 {
        let call = format!("call_capacity_{index}");
        manifest(&mut store, &call, "ses_sender")?;
        let sent = send(&mut store, &call, "ses_mail_parent", "bounded queued mail");
        if index < 64 {
            sent?;
        } else {
            let Err(error @ SubagentError::AgentMailboxFull) = sent else {
                return Err("the 65th pending message did not return a capacity refusal".into());
            };
            assert_eq!(
                error.to_string(),
                "agent message: the recipient's agent mailbox is full"
            );
        }
    }
    assert_eq!(count(&store)?, 64);
    let batch = mail_batch(&store, "ses_mail_parent", 1)?.ok_or("batch")?;
    assert_eq!(batch.contents().len(), 8);
    capture_mail(&mut store, &batch, "ses_mail_parent", 1, true, true)?;
    send(
        &mut store,
        "call_capacity_64",
        "ses_mail_parent",
        "bounded queued mail",
    )?;
    assert_eq!(count(&store)?, 65);
    Ok(())
}

#[test]
fn interleaved_mail_keeps_admission_order_and_only_acknowledges_results() -> TestResult {
    let mut store = mail_family()?;
    finished_mail(
        &mut store,
        "mixed_first",
        SubagentTerminal::Failed {
            error: "first-result-marker".into(),
        },
    )?;
    publish_mail(&mut store)?;
    manifest(&mut store, "call_mixed", "ses_sender")?;
    send(
        &mut store,
        "call_mixed",
        "ses_mail_parent",
        "middle-message-marker",
    )?;
    finished_mail(
        &mut store,
        "mixed_last",
        SubagentTerminal::Failed {
            error: "last-result-marker".into(),
        },
    )?;
    publish_mail(&mut store)?;
    let parent = ses("ses_mail_parent");
    let batch = OperationMailBatch::prepare(&store, &parent, StepNumber::new(1).ok_or("step")?)?
        .ok_or("mixed batch")?;
    assert_eq!(batch.contents().len(), 3);
    assert!(batch.contents()[0].contains("first-result-marker"));
    assert!(batch.contents()[1].contains("middle-message-marker"));
    assert!(batch.contents()[2].contains("last-result-marker"));
    capture_mail(&mut store, &batch, "ses_mail_parent", 1, true, true)?;
    let rendered = presented_rows_classified(&store, &parent, None, None, u64::MAX, None)?;
    assert_eq!(
        rendered.iter().map(|(_, text)| text).collect::<Vec<_>>(),
        batch.contents().iter().collect::<Vec<_>>()
    );
    assert_eq!(
        OperationMailBatch::captured_receipts(&store, &parent)?.len(),
        2,
        "arbitrary agent mail acquired an operation acknowledgement"
    );
    SubagentService::acknowledge_presented_on(&mut store, &parent)?;
    assert_eq!(pending_mail(&store)?, 0);
    assert_eq!(
        count(&store)?,
        1,
        "result acknowledgement erased the agent message"
    );
    assert!(!OperationMailBatch::has_unpresented(&store, &parent)?);
    assert_eq!(
        presented_rows_classified(&store, &parent, None, None, u64::MAX, None)?,
        rendered
    );
    Ok(())
}

/// Whether a batch offers an excerpt: its quote header names the part sent.
fn excerpted(batch: &crate::inbox::operation_mail::OperationMailBatch) -> bool {
    batch.contents().first().is_some_and(|text| {
        text.lines()
            .next()
            .is_some_and(|header| header.contains("(first "))
    })
}

#[test]
fn budgeted_mail_reopens_in_order_and_replays_only_the_offered_excerpt() -> TestResult {
    use crate::inbox::operation_mail::excerpt_source;
    let dir = tempfile::tempdir()?;
    let database = dir.path().join("mail.sqlite");
    let open = || mail_store_on(EventStore::open(&database, "0.0.1")?);
    let mut store = open()?;
    family(&mut store)?;
    let parent = "ses_mail_parent";
    let large = format!("{}hidden tail", "\u{2603}".repeat(10_000));
    let mut queue = |call: &str, text: &str| -> Result<_, Box<dyn std::error::Error>> {
        manifest(&mut store, call, "ses_sender")?;
        Ok(send(&mut store, call, parent, text)?.input)
    };
    queue("call_first", "first")?;
    let id = queue("call_large", &large)?;
    queue("call_last", "last")?;
    let page = mail_batch(&store, parent, 1)?.ok_or("missing mail")?;
    let original = page.contents().to_vec();
    let fits = |items: &[String]| items.iter().map(String::len).sum::<usize>() <= 900;
    let (first, fitted) = page.shrink_to_fit(true, fits)?;
    assert!(fitted && !excerpted(&first));
    assert_eq!(first.contents(), &original[..1]);
    capture_mail(&mut store, &first, parent, 1, true, true)?;
    drop(store);

    let mut store = open()?;
    let page = mail_batch(&store, parent, 2)?.ok_or("lost queued mail")?;
    assert_eq!(page.contents(), &original[1..]);
    // Nothing fits: the smallest excerpt is still offered, for admission to
    // make room for by compacting, never withheld behind a sent request.
    let (smallest, fitted) = page.clone().shrink_to_fit(true, |_| false)?;
    assert!(!fitted && excerpted(&smallest));
    assert!(
        smallest.contents()[0].starts_with("Agent message from ses_sender (first 3 of 30011 bytes")
    );
    // Without read_history the recipient is told the rest is unavailable.
    let (blind, fitted) = page.clone().shrink_to_fit(false, fits)?;
    assert!(fitted && !blind.contents()[0].contains("read_history"));
    assert!(blind.contents()[0].contains("not available in this conversation"));
    let (excerpt, fitted) = page.shrink_to_fit(true, fits)?;
    assert!(fitted);
    let offered = &excerpt.contents()[0];
    assert!(offered.contains("read_history") && offered.contains(id.as_str()));
    assert!(offered.contains('\u{2603}') && !offered.contains("hidden tail"));
    capture_mail(&mut store, &excerpt, parent, 2, true, false)?;
    assert!(excerpt_source(&store, &ses(parent), &id)?.is_none());
    capture_mail(&mut store, &excerpt, parent, 2, true, true)?;
    drop(store);

    let store = open()?;
    assert_eq!(replay_mail(&store, parent)?[1].1, *offered);
    assert_eq!(
        excerpt_source(&store, &ses(parent), &id)?.as_ref(),
        Some(&original[1])
    );
    assert!(excerpt_source(&store, &ses("ses_mail_foreign"), &id)?.is_none());
    assert_eq!(
        mail_batch(&store, parent, 3)?
            .ok_or("last message")?
            .contents(),
        &original[2..]
    );
    Ok(())
}

/// A zero-body retrieval reference captures and replays byte-for-byte
/// identically, and `read_history` still retrieves the full message.
#[test]
fn reference_mail_captures_and_replays_byte_for_byte() -> TestResult {
    use crate::inbox::operation_mail::excerpt_source;
    let dir = tempfile::tempdir()?;
    let database = dir.path().join("mail.sqlite");
    let open = || mail_store_on(EventStore::open(&database, "0.0.1")?);
    let mut store = open()?;
    family(&mut store)?;
    let parent = "ses_mail_parent";
    let large = format!("{}hidden tail", "\u{2603}".repeat(10_000));
    manifest(&mut store, "call_large", "ses_sender")?;
    let id = send(&mut store, "call_large", parent, &large)?.input;
    let page = mail_batch(&store, parent, 1)?.ok_or("missing mail")?;
    let original = page.contents().to_vec();
    // Nothing fits: shrink to the smallest excerpt, then convert the
    // retained singleton to its zero-body reference.
    let (shrunk, fitted) = page.shrink_to_fit(true, |_| false)?;
    assert!(!fitted && excerpted(&shrunk));
    let reference = shrunk.to_reference(true)?;
    assert_eq!(reference.contents().len(), 1);
    let offered = &reference.contents()[0];
    assert!(
        offered.starts_with("[Agent mail omitted to fit: "),
        "{offered}"
    );
    assert!(offered.contains("read_history") && offered.contains(id.as_str()));
    assert!(!offered.contains('\u{2603}'));
    capture_mail(&mut store, &reference, parent, 1, true, true)?;
    drop(store);

    let store = open()?;
    let replayed = replay_mail(&store, parent)?;
    assert_eq!(replayed.len(), 1);
    assert_eq!(
        replayed[0].1, *offered,
        "replay diverged from live reference"
    );
    assert_eq!(
        excerpt_source(&store, &ses(parent), &id)?.as_ref(),
        Some(&original[0]),
        "reference capture lost read_history retrieval"
    );
    assert!(excerpt_source(&store, &ses("ses_mail_foreign"), &id)?.is_none());
    Ok(())
}
