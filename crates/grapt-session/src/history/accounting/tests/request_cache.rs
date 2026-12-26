use super::*;
use grapt_store::event::request_cache::{self, RequestCacheFact};
use grapt_types::request_cache::{RequestCacheFingerprint, RequestComponents};
fn fact(
    attempt: &str,
    step: u32,
    tool: u8,
    target: u8,
) -> Result<RequestCacheFact, Box<dyn std::error::Error>> {
    Ok(RequestCacheFact {
        attempt: PhysicalAttemptId::new(attempt).ok_or("attempt")?,
        step: StepNumber::new(step).ok_or("step")?,
        fingerprint: Some(
            RequestCacheFingerprint::new(
                RequestComponents {
                    target: [target; 32],
                    cache_key: [2; 32],
                    routing: [3; 32],
                    tools: [tool; 32],
                    instructions: [5; 32],
                    options: [6; 32],
                    input: [7; 32],
                },
                vec![[8; 32]],
                1,
            )
            .ok_or("fingerprint")?,
        ),
    })
}
#[test]
fn durable_request_comparison_survives_read_restart_and_exports_only_its_own_attempt() -> TestResult
{
    let conn = Fixture::new("durable-request-cache")?;
    schema(&conn)?;
    let first = fact("pat_cache_one", 1, 4, 1)?;
    row(
        &conn,
        "ses_cache",
        0,
        "session.request.cache.1",
        &request_cache::encode(&first),
    )?;
    open(&conn, "ses_cache", 1, "pat_cache_one", 1)?;
    let snapshot = conn.read("ses_cache")?;
    let request = snapshot
        .attempts
        .first()
        .and_then(|a| a.request_cache.as_ref())
        .ok_or("request absent")?;
    assert!(request.previous_attempt.is_none() && request.comparison.is_none());
    let second = fact("pat_cache_two", 2, 9, 1)?;
    row(
        &conn,
        "ses_cache",
        2,
        "session.request.cache.1",
        &request_cache::encode(&second),
    )?;
    let opened = AssistantMessageOpenedFact::new(
        second.attempt.clone(),
        second.step,
        "msg_cache_two".parse()?,
    );
    row(
        &conn,
        "ses_cache",
        3,
        "session.assistant-message.opened.1",
        &session_message::encode_opened(&opened),
    )?;
    let snapshot = conn.read("ses_cache")?;
    let request = snapshot
        .attempts
        .iter()
        .find(|a| a.attempt == second.attempt)
        .and_then(|a| a.request_cache.as_ref())
        .ok_or("second request absent")?;
    assert_eq!(request.previous_attempt.as_ref(), Some(&first.attempt));
    assert_eq!(
        request
            .comparison
            .as_ref()
            .ok_or("comparison absent")?
            .changed_components,
        vec!["tools"]
    );
    assert_eq!(request.admitted_ms, 102);
    conn.finish()
}
#[test]
fn durable_request_corruption_refuses_instead_of_becoming_an_unknown_miss() -> TestResult {
    let conn = Fixture::new("request-cache-corruption")?;
    schema(&conn)?;
    let value = request_cache::encode(&fact("pat_cache", 1, 4, 1)?);
    row(
        &conn,
        "ses_cache_negative",
        -1,
        "session.request.cache.1",
        &value,
    )?;
    assert!(conn.read("ses_cache_negative").is_err());
    row(
        &conn,
        "ses_cache_version",
        0,
        "session.request.cache.3",
        &value,
    )?;
    assert!(conn.read("ses_cache_version").is_err());
    row(
        &conn,
        "ses_cache_duplicate",
        0,
        "session.request.cache.1",
        &value,
    )?;
    row(
        &conn,
        "ses_cache_duplicate",
        1,
        "session.request.cache.1",
        &value,
    )?;
    assert!(conn.read("ses_cache_duplicate").is_err());
    row(
        &conn,
        "ses_cache_step",
        0,
        "session.request.cache.1",
        &value,
    )?;
    open(&conn, "ses_cache_step", 1, "pat_cache", 2)?;
    assert!(conn.read("ses_cache_step").is_err());
    conn.finish()
}

#[test]
fn a_usage_only_retry_joins_its_durable_request_step_without_inheriting_a_model() -> TestResult {
    let conn = Fixture::new("request-cache-usage-retry")?;
    schema(&conn)?;
    open(&conn, "ses_cache_retry", 0, "pat_first", 1)?;
    let retry = fact("pat_retry", 1, 4, 1)?;
    row(
        &conn,
        "ses_cache_retry",
        1,
        "session.request.cache.1",
        &request_cache::encode(&retry),
    )?;
    usage(&conn, "ses_cache_retry", 2, "pat_retry", 7)?;
    let ended = grapt_store::event::session_step_ended::StepEndedFact::new(
        retry.step,
        grapt_types::ProviderCompletionDisposition::AssertedComplete,
    );
    row(
        &conn,
        "ses_cache_retry",
        3,
        "session.step.ended.2",
        &grapt_store::event::session_step_ended::encode(&ended),
    )?;
    let snapshot = conn.read("ses_cache_retry")?;
    let attempt = snapshot
        .attempts
        .iter()
        .find(|attempt| attempt.attempt == retry.attempt)
        .ok_or("retry omitted")?;
    assert_eq!(attempt.step, Some(retry.step));
    assert!(attempt.terminal_observed);
    assert!(attempt.step_terminal.is_some());
    assert!(attempt.selection.is_none() && attempt.opening.is_none());
    assert!(attempt.request_cache.is_some());
    conn.finish()
}

#[test]
fn an_unrecorded_retry_or_summary_breaks_request_adjacency() -> TestResult {
    for mode in ["usage-only", "summary"] {
        let conn = Fixture::new(&format!("request-cache-legacy-{mode}"))?;
        schema(&conn)?;
        let first = fact("pat_cache_one", 1, 4, 1)?;
        row(
            &conn,
            "ses_cache_legacy",
            0,
            "session.request.cache.1",
            &request_cache::encode(&first),
        )?;
        open(&conn, "ses_cache_legacy", 1, "pat_cache_one", 1)?;
        if mode == "usage-only" {
            usage(&conn, "ses_cache_legacy", 2, "pat_legacy", 7)?;
        } else {
            let coordinates = grapt_store::event::compaction_call::CallCoordinates {
                compaction: grapt_types::CompactionId::new("cache-legacy").ok_or("compaction")?,
                attempt: PhysicalAttemptId::new("pat_legacy").ok_or("attempt")?,
                step: StepNumber::new(1).ok_or("step")?,
            };
            row(
                &conn,
                "ses_cache_legacy",
                2,
                "session.compaction.call.started.1",
                &grapt_store::event::compaction_call::encode_started(&coordinates),
            )?;
        }
        let second = fact("pat_cache_two", 2, 9, 1)?;
        row(
            &conn,
            "ses_cache_legacy",
            3,
            "session.request.cache.1",
            &request_cache::encode(&second),
        )?;
        let opened = AssistantMessageOpenedFact::new(
            second.attempt.clone(),
            second.step,
            "msg_cache_two".parse()?,
        );
        row(
            &conn,
            "ses_cache_legacy",
            4,
            "session.assistant-message.opened.1",
            &session_message::encode_opened(&opened),
        )?;
        let snapshot = conn.read("ses_cache_legacy")?;
        let request = snapshot
            .attempts
            .iter()
            .find(|a| a.attempt == second.attempt)
            .and_then(|a| a.request_cache.as_ref())
            .ok_or("second request absent")?;
        assert!(
            request.previous_attempt.is_none() && request.comparison.is_none(),
            "compared across {mode} without its fingerprint"
        );
        if mode == "summary" {
            assert_eq!(
                request.previous_coding_attempt.as_ref(),
                Some(&first.attempt),
                "cold summary must not mask coding-to-coding continuity"
            );
            assert_eq!(
                request
                    .coding_comparison
                    .as_ref()
                    .ok_or("coding comparison absent")?
                    .changed_components,
                vec!["tools"]
            );
        } else {
            assert!(request.previous_coding_attempt.is_none());
        }
        conn.finish()?;
    }
    Ok(())
}

#[test]
fn request_cache_v2_decodes_boundary_reason_and_preserves_coding_chain_across_cold_summary(
) -> TestResult {
    let conn = Fixture::new("request-cache-v2-coding-chain")?;
    schema(&conn)?;
    let first = fact("pat_code_1", 1, 4, 1)?;
    let summary = fact("pat_summary_cold", 1, 9, 2)?;
    let second = request_cache::RequestCacheFactV2 {
        fact: fact("pat_code_2", 2, 4, 1)?,
        boundary_reason: Some(grapt_types::request_cache::PrefixBoundaryReason::Compaction),
        wire_bytes: Some(2048),
        stable_prefix_bytes: Some(1024),
        compiler_mode: Some(grapt_types::request_cache::ContextCompilerMode::Compiler),
    };
    row(
        &conn,
        "ses_v2",
        0,
        "session.request.cache.1",
        &request_cache::encode(&first),
    )?;
    open(&conn, "ses_v2", 1, "pat_code_1", 1)?;
    row(
        &conn,
        "ses_v2",
        2,
        "session.request.cache.1",
        &request_cache::encode(&summary),
    )?;
    let coords = grapt_store::event::compaction_call::CallCoordinates {
        compaction: grapt_types::CompactionId::new("cmp_cold").ok_or("compaction")?,
        attempt: summary.attempt.clone(),
        step: StepNumber::new(1).ok_or("step")?,
    };
    row(
        &conn,
        "ses_v2",
        3,
        "session.compaction.call.started.1",
        &grapt_store::event::compaction_call::encode_started(&coords),
    )?;
    row(
        &conn,
        "ses_v2",
        4,
        "session.request.cache.2",
        &request_cache::encode_v2(&second),
    )?;
    let opened2 = AssistantMessageOpenedFact::new(
        second.fact.attempt.clone(),
        second.fact.step,
        "msg_code_2".parse()?,
    );
    row(
        &conn,
        "ses_v2",
        5,
        "session.assistant-message.opened.1",
        &session_message::encode_opened(&opened2),
    )?;
    let snapshot = conn.read("ses_v2")?;
    let req = snapshot
        .attempts
        .iter()
        .find(|a| a.attempt.as_str() == "pat_code_2")
        .and_then(|a| a.request_cache.as_ref())
        .ok_or("pat_code_2 request missing")?;
    assert_eq!(
        req.boundary_reason,
        Some(grapt_types::request_cache::PrefixBoundaryReason::Compaction)
    );
    assert_eq!(req.wire_bytes, Some(2048));
    assert_eq!(req.stable_prefix_bytes, Some(1024));
    assert_eq!(
        req.previous_coding_attempt.as_ref().map(|a| a.as_str()),
        Some("pat_code_1")
    );
    assert!(
        req.coding_comparison
            .as_ref()
            .ok_or("coding comparison missing")?
            .identical
    );
    conn.finish()
}

#[test]
fn unknown_dispatched_attempt_resets_coding_adjacency() -> TestResult {
    use grapt_store::{
        AggregateId, AppendInput, AttemptRecordCeiling, EventStore, ReserveInput,
        TerminalCoordinates,
    };
    use grapt_types::{
        AttemptOrdinal, BoundedAttemptId, BoundedSessionId, DurableAttemptReceipt, EventVersion,
        RequestSentMarker, ReservedMarker, SessionId, Timestamp,
    };
    use std::num::NonZeroU32;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("database.sqlite3");
    let mut store = EventStore::open(&path, "unknown-resets-coding")?;
    let session: SessionId = "ses_unk".parse()?;
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    let writer = store.fencing_token(&AggregateId::Session(session.clone()))?;
    let bound = NonZeroU32::new(4096).ok_or("bound")?;
    let ceiling = AttemptRecordCeiling::new(bound);

    let first = fact("pat_code_u1", 1, 4, 1)?;
    let second = fact("pat_code_u2", 3, 9, 1)?;
    let unknown = PhysicalAttemptId::new("pat_unknown_mid").ok_or("attempt")?;
    let receipt = DurableAttemptReceipt::reserved(
        BoundedAttemptId::new(unknown.clone(), bound).map_err(|e| format!("{e:?}"))?,
        BoundedSessionId::new(session.clone(), bound).map_err(|e| format!("{e:?}"))?,
        StepNumber::new(2).ok_or("step")?,
        AttemptOrdinal::new(1).ok_or("ordinal")?,
        ReservedMarker::new(Timestamp::from_millis(100)),
    );
    let terminal = TerminalCoordinates::new("evt_unk_term".parse()?, 102);
    store.reserve_attempt_receipt(&ReserveInput {
        receipt: &receipt,
        writer,
        terminal: &terminal,
        ceiling,
    })?;
    let tx = store.governed_transaction()?;
    for (rc_id, open_id, msg_id, ts, item) in [
        ("evt_rc_u1", "evt_open_u1", "msg_u1", 100_i64, &first),
        ("evt_rc_u2", "evt_open_u2", "msg_u2", 103_i64, &second),
    ] {
        EventStore::append_within(
            &tx,
            AppendInput {
                id: &rc_id.parse()?,
                aggregate: AggregateId::Session(session.clone()),
                writer,
                kind_name: request_cache::KIND,
                version: EventVersion::new(1).ok_or("ver")?,
                created_ms: ts,
                data: &request_cache::encode(item),
            },
            &mut [],
        )?;
        grapt_store::session_message::record_opened(
            &tx,
            &session,
            &open_id.parse()?,
            writer,
            ts + 1,
            &AssistantMessageOpenedFact::new(item.attempt.clone(), item.step, msg_id.parse()?),
            &mut [],
        )?;
        if ts == 100 {
            EventStore::permit_attempt_send_within(
                &tx,
                &unknown,
                writer,
                ceiling,
                RequestSentMarker::new(Timestamp::from_millis(102)),
            )?;
        }
    }
    tx.commit()?.discard();
    drop(store);

    let log = grapt_store::EventLog::open_read_only(&path)?;
    let snapshot =
        log.read_snapshot(|source| SessionHistoryStore::accounting_snapshot(source, &session))??;
    let req = snapshot
        .attempts
        .iter()
        .find(|a| a.attempt.as_str() == "pat_code_u2")
        .and_then(|a| a.request_cache.as_ref())
        .ok_or("pat_code_u2 missing")?;
    assert!(
        req.previous_coding_attempt.is_none() && req.coding_comparison.is_none(),
        "unknown attempt between coding calls must reset coding adjacency"
    );
    Ok(())
}

/// Only a retry sent to the target its message was opened on keeps the model.
#[test]
fn a_retry_keeps_its_model_only_while_its_target_is_unchanged() -> TestResult {
    let conn = Fixture::new("request-cache-retry-model")?;
    schema(&conn)?;
    let session = "ses_cache_model";
    for (seq, attempt, target) in [(0, "pat_a", 1), (2, "pat_b", 1), (4, "pat_c", 2)] {
        let request = request_cache::encode(&fact(attempt, 1, 4, target)?);
        row(&conn, session, seq, "session.request.cache.1", &request)?;
        usage(&conn, session, seq + 1, attempt, 7)?;
    }
    let opened = AssistantMessageOpenedFact::new(
        PhysicalAttemptId::new("pat_a").ok_or("attempt")?,
        StepNumber::new(1).ok_or("step")?,
        "msg_cache_model".parse()?,
    )
    .with_selection(session_message::AssistantSelection::new(
        grapt_types::AgentId::new("fixture").ok_or("agent")?,
        grapt_types::ProviderId::new("fixture").ok_or("provider")?,
        grapt_types::ModelId::new("fixture-model").ok_or("model")?,
        None,
    ));
    let opened = session_message::encode_opened(&opened);
    row(
        &conn,
        session,
        6,
        "session.assistant-message.opened.2",
        &opened,
    )?;
    let attempts = conn.read(session)?.attempts;
    let proven = attempts.iter().map(|attempt| attempt.selection.is_some());
    assert_eq!(proven.collect::<Vec<_>>(), [true, true, false]);
    conn.finish()
}
