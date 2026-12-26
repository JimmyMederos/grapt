use super::*;
use crate::continuation::reused::REUSED_QUERIES;
use crate::continuation::tool_history;
use grapt_store::artifact::{ArtifactKind, CaptureBound, Sensitivity};
use grapt_store::event::session_message::{encode_appended, ContentAppendedFact};
use grapt_types::{
    CaptureDisposition, ContentKind, ContentOrdinal, EventSeq, NormalizedContentItem,
    PhysicalAttemptId,
};
use tool_history::{selected::BATCH_QUERIES, PERMISSION_QUERIES};

fn take_queries() -> (usize, usize, i32) {
    (
        REUSED_QUERIES.replace(0),
        PERMISSION_QUERIES.replace(0),
        BATCH_QUERIES.replace(0),
    )
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn fixture(artifacts: &FilesystemArtifactStore) -> TestResult<(EventStore, SessionId, EventSeq)> {
    let mut store = EventStore::open_in_memory()?;
    let session: SessionId = "ses_ledger".parse()?;
    let aggregate = grapt_store::AggregateId::Session(session.clone());
    store.elect_writer(&aggregate)?;
    let writer = store.fencing_token(&aggregate)?;
    let mut seq = 0;
    for i in 0..35 {
        // Two retained calls use the same provider id and different arguments.
        let call = ToolCallId::new(format!("call_{}", if i == 20 { 10 } else { i })).ok_or("id")?;
        let mut push = |kind, data| {
            append_test_event(
                &mut store,
                &session,
                writer,
                &format!("evt_{i}_{kind}").replace('.', "_"),
                kind,
                &data,
            )
        };
        if i != 4 {
            push(
                "session.tool.input.started",
                serde_json::json!({
                    "sessionID": session.as_str(), "assistantMessageID": "msg_ledger",
                    "callID": call.as_str(), "name": "read"
                }),
            )?;
            let payload = artifacts.capture(
                std::io::Cursor::new(format!("arg_{i}")),
                CaptureBound::new(1024, 4096).ok_or("bound")?,
                ArtifactKind::CapturedOutput,
                Sensitivity::Ordinary,
            )?;
            push(
                "session.content.appended",
                encode_appended(&ContentAppendedFact::new(
                    "msg_ledger".parse()?,
                    NormalizedContentItem::new(
                        ContentOrdinal::new(i),
                        ContentKind::Tool { call: call.clone() },
                        payload.reference().clone(),
                    ),
                    CaptureDisposition::Complete,
                )?),
            )?;
        }
        if i == 34 {
            push(
                "session.tool.nested.started",
                serde_json::json!({"attempt": "att_test", "call": call.as_str()}),
            )?;
        }
        let outcome = if i == 7 {
            ToolTerminalOutcome::Failed {
                reason: grapt_types::ToolFailureReason::EffectUnknown,
                detail: None,
            }
        } else {
            ToolTerminalOutcome::Completed { output: None }
        };
        seq = push(
            "session.tool.terminal",
            session_tool_terminal::encode(&session_tool_terminal::ToolTerminalFact::new(
                PhysicalAttemptId::new("att_test").ok_or("attempt")?,
                call,
                outcome,
            )),
        )?;
    }
    Ok((store, session, EventSeq::new(seq + 1)))
}

#[test]
fn batch_matches_exact_reads_and_eliminates_per_call_queries() -> TestResult {
    let dir = tempfile::tempdir()?;
    let artifacts = open_test_artifacts(dir.path())?;
    let (store, session, until) = fixture(&artifacts)?;
    take_queries();
    let (receipts, omitted) =
        collect_tool_receipts(&store, &artifacts, &StubHost, &session, until)?;
    assert!(omitted);
    assert_eq!(receipts.len(), MAX_LEDGER_CALLS);
    assert_eq!(take_queries(), (1, 0, 1));
    assert_eq!(receipts[2].tool, "unknown tool");
    assert!(receipts[5].effect_unknown);
    assert_eq!(receipts[8].arguments, "arg_10");
    assert_eq!(receipts[18].arguments, "arg_20");
    assert_eq!(receipts[31].arguments, "arg_33");
    let mut ledger = String::new();
    tool_ledger(
        &store,
        &artifacts,
        &StubHost,
        &session,
        None,
        until,
        &mut ledger,
    )?;
    assert_eq!(take_queries(), (1, 0, 1));
    assert_eq!(ledger.matches("arg_20 ").count(), 2);
    let window = model_terminals(&store, &session, None, until, MAX_LEDGER_CALLS + 1)?;
    let reused = crate::continuation::reused::ReusedCalls::read(&store, &session)?;
    for ((seq, fact), receipt) in window
        .rows
        .iter()
        .take(MAX_LEDGER_CALLS)
        .rev()
        .zip(&receipts)
    {
        let shown = reused.label(fact.call(), *seq);
        assert_eq!(receipt.call_id, shown);
        let exact = tool_history::stored_calls_for(
            &store,
            &session,
            &artifacts,
            &StubHost,
            window.bounds(),
            Some(&shown),
            None,
        )?;
        let first = exact.first();
        assert_eq!(
            receipt.arguments,
            first.map_or("", |row| row.arguments.as_str())
        );
        assert_eq!(
            receipt.tool,
            first
                .and_then(|row| row.tool.as_ref())
                .map_or("unknown tool", grapt_provider::ToolName::as_str)
        );
    }
    assert_eq!(take_queries(), (1 + MAX_LEDGER_CALLS, MAX_LEDGER_CALLS, 0));
    tool_history::durable_tool_rows(&store, &session, &artifacts, &StubHost, None, Some(until))?;
    assert_eq!(take_queries(), (1, 1, 0));
    Ok(())
}

#[test]
fn retained_queries_have_no_correlated_subquery() -> TestResult {
    let store = EventStore::open_in_memory()?;
    let terminals = ledger::sql("1");
    for sql in [&terminals, &tool_history::selected::sql("1")] {
        let mut plan = store
            .connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let details = plan
            .query_map(("ses_plan", 100, "[]", 33), |row| row.get::<_, String>(3))?
            .collect::<Result<Vec<_>, _>>()?;
        if sql == &terminals {
            assert!(
                details
                    .iter()
                    .any(|line| line.contains("AUTOMATIC COVERING INDEX")
                        && line.contains("LEFT-JOIN")),
                "{details:?}"
            );
            assert!(
                details.iter().all(|line| !line.contains("TEMP B-TREE")),
                "{details:?}"
            );
        }
        assert!(
            details.iter().all(|line| !line.contains("CORRELATED")),
            "{details:?}"
        );
        assert!(
            details
                .iter()
                .any(|line| line.contains("event_aggregate_type_seq_idx")),
            "{details:?}"
        );
    }
    Ok(())
}

#[test]
fn exact_content_spans_the_cut_but_metadata_does_not() -> TestResult {
    let dir = tempfile::tempdir()?;
    let artifacts = open_test_artifacts(dir.path())?;
    let (mut store, session, until) = fixture(&artifacts)?;
    let writer = store.fencing_token(&grapt_store::AggregateId::Session(session.clone()))?;
    let identity = append_test_event(
        &mut store,
        &session,
        writer,
        "evt_corrupt_identity",
        "session.tool.input.started",
        &serde_json::json!({"callID":"call_4"}),
    )?;
    assert_eq!(identity, until.value());
    let payload = artifacts.capture(
        std::io::Cursor::new("late arguments"),
        CaptureBound::new(1024, 4096).ok_or("bound")?,
        ArtifactKind::CapturedOutput,
        Sensitivity::Ordinary,
    )?;
    let content = encode_appended(&ContentAppendedFact::new(
        "msg_ledger".parse()?,
        NormalizedContentItem::new(
            ContentOrdinal::new(0),
            ContentKind::Tool {
                call: ToolCallId::new("call_4").ok_or("call")?,
            },
            payload.reference().clone(),
        ),
        CaptureDisposition::Complete,
    )?);
    append_test_event(
        &mut store,
        &session,
        writer,
        "evt_late_content",
        "session.content.appended",
        &content,
    )?;
    let (receipts, _) = collect_tool_receipts(&store, &artifacts, &StubHost, &session, until)?;
    assert_eq!(receipts[2].arguments, "late arguments");
    let mut ledger = String::new();
    let error = tool_ledger(
        &store,
        &artifacts,
        &StubHost,
        &session,
        None,
        EventSeq::new(identity + 1),
        &mut ledger,
    )
    .err()
    .ok_or("missing refusal")?;
    let RetainedFactsError::UnreadableWindow(WindowError::Tool(error)) = error else {
        return Err(error.into());
    };
    assert!(matches!(
        error.downcast_ref::<tool_history::ToolRowsError>(),
        Some(tool_history::ToolRowsError::IdentityDecode(_))
    ));
    assert!(ledger.contains("arg_3 ") && !ledger.contains("arg_5 "));
    Ok(())
}

#[test]
fn nested_exclusion_falls_back_on_row_or_byte_overflow() -> TestResult {
    let dir = tempfile::tempdir()?;
    let artifacts = open_test_artifacts(dir.path())?;
    for (count, padding) in [(ledger::MAX_NESTED_ROWS, 0), (1, ledger::MAX_NESTED_BYTES)] {
        let (mut store, session, until) = fixture(&artifacts)?;
        let writer = store.fencing_token(&grapt_store::AggregateId::Session(session.clone()))?;
        let check = |store: &EventStore, overflow, newest| -> TestResult {
            let first = store.connection().query_row(
                &ledger::sql("1"),
                (session.as_str(), i64::try_from(until.value())?, 1, -1),
                |row| row.get::<_, Option<i64>>(0),
            )?;
            assert_eq!(first.is_none(), overflow);
            let window = model_terminals(store, &session, None, until, 1)?;
            assert_eq!(window.rows.len(), 1);
            assert_eq!(window.rows[0].1.call().as_str(), newest);
            Ok(())
        };
        // The fixture already excludes call_34. Starts after the cut still
        // matter, but only the same attempt can exclude call_33.
        for i in 1..count {
            append_test_event(
                &mut store,
                &session,
                writer,
                &format!("evt_fill_{i}"),
                "session.tool.nested.started",
                &serde_json::json!({"attempt": format!("att_{i}"), "call":"call_33"}),
            )?;
        }
        check(&store, false, "call_33")?;
        append_test_event(
            &mut store,
            &session,
            writer,
            "evt_excess",
            "session.tool.nested.started",
            &serde_json::json!({"attempt":"att_test", "call":"call_33", "pad":"x".repeat(padding)}),
        )?;
        check(&store, true, "call_32")?;
    }
    Ok(())
}

#[test]
fn corrupt_content_fallback_preserves_the_exact_reader_error() -> TestResult {
    let dir = tempfile::tempdir()?;
    let artifacts = open_test_artifacts(dir.path())?;
    let (mut store, session, until) = fixture(&artifacts)?;
    let writer = store.fencing_token(&grapt_store::AggregateId::Session(session.clone()))?;
    append_test_event(
        &mut store,
        &session,
        writer,
        "evt_broken",
        "session.content.appended",
        &serde_json::json!({"item":{"kind":"tool","call":"call_33"}}),
    )?;
    let window = model_terminals(&store, &session, None, until, 1)?;
    let reader = window.reader(&store, &session, &artifacts, &StubHost)?;
    let targets = window.targets(1);
    let exact = reader
        .calls(Some(&targets[0]), None)
        .err()
        .ok_or("expected corrupt content")?;
    let selected = reader.select(&targets, &window.visibility)?;
    let actual = selected
        .get(&targets[0])
        .err()
        .ok_or("expected fallback refusal")?;
    assert!(matches!(actual, WindowError::History { .. }));
    assert_eq!(actual.to_string(), exact.to_string());
    Ok(())
}
