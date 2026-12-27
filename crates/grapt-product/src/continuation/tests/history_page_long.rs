//! Lifetime transcript growth must not consume a single page's read allowance.
use super::*;
use serde_json::Value;

#[path = "history_listing.rs"]
mod listing;

fn bind_artifacts(
    fixture: &mut Fixture,
    app: &Arc<crate::application::ServerApplication>,
) -> Result<(), String> {
    fixture.inbox = Some(FixtureGateway::over(app.inbox_gateway()));
    fixture.artifacts = Some(Arc::new(
        FilesystemArtifactStore::open(
            fixture._scratch.0.join("dogfood-artifacts"),
            crate::application::PRODUCTION_ARTIFACT_KEY.to_vec(),
            Box::new(FixedClock),
        )
        .map_err(|error| error.to_string())?,
    ));
    Ok(())
}

fn compact(fixture: &Fixture, ordinal: u32) -> Result<(), String> {
    let id =
        grapt_types::CompactionId::new(format!("history-paging-{ordinal}")).ok_or("compaction")?;
    let (session, input) = (fixture.session.clone(), fixture.input.clone());
    let prompt = fixture.on_writer(move |inbox| {
        inbox
            .promoted_input(&session, &input)
            .map(|promoted| promoted.text)
            .map_err(|error| error.to_string())
    })??;
    let selected = fixture
        .continuation(fixture.input.clone())?
        .prepare_summary(&prompt, &id, 128_000)?;
    super::super::summary_tests::commit_selection(fixture, &selected, id)
}

/// One message's public row, read as a single-message lookup is.
fn message_json(
    app: &crate::application::ServerApplication,
    session: &SessionId,
    message: &MessageId,
) -> Result<Option<String>, String> {
    let (session, message) = (session.clone(), message.clone());
    app.read_blocking(
        move |read| {
            crate::history::History::from_read(*read)
                .message_json(&session, &message)
                .map_err(|error| error.to_string())
        },
        std::convert::identity,
    )
}

fn traverse(
    app: &crate::application::ServerApplication,
    session: &SessionId,
    order: &str,
) -> Result<Vec<Value>, String> {
    let mut query = json!({"limit":"7", "order":order});
    let mut rows = Vec::new();
    let mut tied_boundary = false;
    loop {
        let (response, _) = page(app, session, query)?;
        let batch = response["data"].as_array().ok_or("history page")?;
        if batch.is_empty() {
            break;
        }
        assert!(batch.len() <= 7);
        if let Some(last) = rows.last() {
            let last: &Value = last;
            tied_boundary |= last["time"]["created"] == batch[0]["time"]["created"];
        }
        rows.extend(batch.iter().cloned());
        assert!(rows.len() <= 1000, "paging repeated or failed to advance");
        query = json!({"limit":"7", "cursor":response["cursor"]["next"]});
    }
    assert!(
        tied_boundary,
        "fixture did not cross rows sharing created_ms"
    );
    Ok(rows)
}

/// Settle one failed execution for `ordinal` and record its repeated-context notice.
fn record_failed_execution_with_notice(
    app: &crate::application::ServerApplication,
    session: &SessionId,
    ordinal: u32,
) -> Result<(), String> {
    let execution =
        grapt_types::ExecutionId::new(format!("exe_history_long_{ordinal}")).ok_or("execution")?;
    let (clock, minting, session) = (
        Arc::clone(&app.clock),
        Arc::clone(&app.ids),
        session.clone(),
    );
    app.on_writer(move |held| -> Result<(), String> {
        let authorities = grapt_types::DeterministicAuthorities::new(&*clock, &*minting);
        grapt_session::execution::begin(held.store_mut(), &authorities, &session, &execution)
            .map_err(|error| error.to_string())?;
        grapt_session::execution::settle_failed(
            held.store_mut(),
            &authorities,
            &session,
            &execution,
            grapt_session::execution::Failure::Generic,
        )
        .map_err(|error| error.to_string())?;
        grapt_session::notice::record_context_repeated(
            held.store_mut(),
            &authorities,
            &session,
            &execution,
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    })??;
    Ok(())
}

/// Rewind the session to just before `before`, hiding it and everything after.
fn rewind_before(
    app: &crate::application::ServerApplication,
    session: &SessionId,
    before: MessageId,
) -> Result<(), String> {
    let (clock, minting, session) = (
        Arc::clone(&app.clock),
        Arc::clone(&app.ids),
        session.clone(),
    );
    app.on_writer(move |held| -> Result<(), String> {
        let authorities = grapt_types::DeterministicAuthorities::new(&*clock, &*minting);
        let selected = grapt_session::rewind::select(held.store(), &session, &before)
            .map_err(|error| error.to_string())?;
        grapt_session::rewind::commit(
            held.store_mut(),
            &authorities,
            &selected,
            &mut [&mut grapt_session::inbox::InboxProjector],
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    })??;
    Ok(())
}

#[tokio::test]
async fn more_than_128_inputs_failures_and_notices_page_end_to_end_with_compactions(
) -> Result<(), String> {
    let (mut fixture, app, _driver) = long_session("history-lifetime-pages").await?;
    bind_artifacts(&mut fixture, &app)?;
    for ordinal in 1..=150u32 {
        let input: MessageId = format!("msg_history_long_{ordinal}")
            .parse()
            .map_err(|error: grapt_types::IdError| error.to_string())?;
        promote_test_input(
            &app.inbox_gateway(),
            &fixture.session,
            &input,
            &format!("history input {ordinal}"),
        )?;
        fixture.input = input;
        text_step(&app, &fixture, STEPS + ordinal).await?;
        record_failed_execution_with_notice(&app, &fixture.session, ordinal)?;
        if ordinal % 30 == 0 {
            compact(&fixture, ordinal)?;
        }
    }
    let ascending = traverse(&app, &fixture.session, "asc")?;
    assert_eq!(
        ascending.iter().filter(|row| row["type"] == "user").count(),
        151
    );
    assert_eq!(
        ascending
            .iter()
            .filter(|row| row["metadata"]["executionFailure"] == true)
            .count(),
        150
    );
    assert_eq!(
        ascending
            .iter()
            .filter(|row| row["metadata"]["contextRepeated"] == true)
            .count(),
        150
    );
    assert_eq!(
        ascending
            .iter()
            .filter(|row| row["type"] == "compaction")
            .count(),
        5
    );
    let mut descending = traverse(&app, &fixture.session, "desc")?;
    descending.reverse();
    assert_eq!(
        descending, ascending,
        "direction or keyset boundaries lost/duplicated public rows"
    );
    let one = message_json(&app, &fixture.session, &fixture.input)?
        .ok_or("single-message lookup failed after 128 inputs")?;
    assert!(one.contains("history input 150"));
    let before: MessageId = "msg_history_long_140"
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    rewind_before(&app, &fixture.session, before)?;
    let visible = traverse(&app, &fixture.session, "asc")?;
    assert_eq!(
        visible.iter().filter(|row| row["type"] == "user").count(),
        140
    );
    assert_eq!(
        visible
            .iter()
            .filter(|row| row["metadata"]["executionFailure"] == true)
            .count(),
        139
    );
    assert_eq!(
        visible
            .iter()
            .filter(|row| row["type"] == "compaction")
            .count(),
        4
    );
    assert!(
        message_json(&app, &fixture.session, &fixture.input)?.is_none(),
        "rewind resurrected a hidden input in single-message lookup"
    );
    Ok(())
}

#[tokio::test]
async fn a_selected_compaction_reads_past_128_prior_descriptors_in_bounded_batches(
) -> Result<(), String> {
    let (mut fixture, app, _driver) = long_session("history-compaction-pages").await?;
    bind_artifacts(&mut fixture, &app)?;
    for ordinal in 1..=130u32 {
        text_step(&app, &fixture, STEPS + ordinal).await?;
        compact(&fixture, ordinal)?;
    }
    let (last, _) = page(&app, &fixture.session, json!({"limit":"1"}))?;
    assert_eq!(
        last["data"][0]["metadata"]["compactionID"],
        "history-paging-130"
    );
    let mut query = json!({"limit":"11", "order":"asc"});
    let mut compactions = 0;
    loop {
        let (response, _) = page(&app, &fixture.session, query)?;
        let batch = response["data"].as_array().ok_or("history page")?;
        if batch.is_empty() {
            break;
        }
        compactions += batch
            .iter()
            .filter(|row| row["type"] == "compaction")
            .count();
        assert!(compactions <= 130);
        query = json!({"limit":"11", "cursor":response["cursor"]["next"]});
    }
    assert_eq!(compactions, 130);
    Ok(())
}

#[tokio::test]
async fn duplicate_sequences_on_the_next_page_boundary_refuse_instead_of_disappearing(
) -> Result<(), String> {
    let (fixture, app, _driver) = long_session("history-duplicate-boundary").await?;
    let (before, _) = page(&app, &fixture.session, json!({"limit":"1","order":"asc"}))?;
    let cursor = before["cursor"]["next"].clone();
    let input: MessageId = "msg_history_duplicate"
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    promote_test_input(
        &app.inbox_gateway(),
        &fixture.session,
        &input,
        "duplicate coordinates",
    )?;
    {
        let raw =
            rusqlite::Connection::open(&fixture.database).map_err(|error| error.to_string())?;
        let changed = raw.execute(
            "UPDATE session_message SET seq=(SELECT seq FROM session_message WHERE id=?1) WHERE id=?2",
            (fixture.input.as_str(),input.as_str()),
        ).map_err(|error|error.to_string())?;
        assert_eq!(changed, 1, "duplicate fixture did not change one input");
    }
    for query in [
        json!({"limit":"1","order":"asc"}),
        json!({"limit":"1","cursor":cursor}),
    ] {
        let refused = page(&app, &fixture.session, query)
            .err()
            .ok_or("duplicate boundary was served")?;
        assert!(refused.contains("same durable sequence"), "{refused}");
    }
    Ok(())
}

#[tokio::test]
async fn malformed_old_message_facts_are_named_only_on_pages_that_select_the_message(
) -> Result<(), String> {
    let (fixture, app, _driver) = long_session("history-old-fact").await?;
    {
        let raw =
            rusqlite::Connection::open(&fixture.database).map_err(|error| error.to_string())?;
        let changed = raw.execute(
            "UPDATE event SET data='{' WHERE id=(SELECT id FROM event WHERE aggregate_family='session' AND aggregate_id=?1 AND type='session.content.appended.1' ORDER BY seq LIMIT 1)",
            [fixture.session.as_str()],
        ).map_err(|error|error.to_string())?;
        assert_eq!(changed, 1, "corruption fixture did not change one old fact");
    }
    let (newest, _) = page(&app, &fixture.session, json!({"limit":"1"}))?;
    assert_eq!(ids(&newest).len(), 1);
    assert!(
        !names_a_gap(&newest),
        "a page that does not select the gap carried its marker: {newest}"
    );
    // The page that spans the unreadable row is served, and the row that owns
    // the gap names it as data, instead of the page being refused whole.
    let (spanned, _) = page(&app, &fixture.session, json!({"limit":"2","order":"asc"}))?;
    assert!(
        names_a_gap(&spanned),
        "the page spanning an unreadable row carried no marker: {spanned}"
    );
    Ok(())
}

/// Whether any row on this page reports an omitted durable item.
fn names_a_gap(response: &serde_json::Value) -> bool {
    response["data"].as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            row["metadata"]["omittedTotal"]
                .as_u64()
                .is_some_and(|total| total >= 1)
        })
    })
}

#[tokio::test]
async fn malformed_or_oversized_old_notices_spare_new_pages_and_keep_unknown_diagnostics(
) -> Result<(), String> {
    let oversized = json!({
        "kind":"future-too-large", "padding":"x".repeat(grapt_session::notice::MAX_NOTICE_DATA_BYTES)
    })
    .to_string();
    for bad_data in ["{", oversized.as_str()] {
        let (fixture, app, _driver) = long_session("history-old-notice").await?;
        let execution = grapt_types::ExecutionId::new("exe_notice_page").ok_or("execution")?;
        let (clock, minting, session) = (
            Arc::clone(&app.clock),
            Arc::clone(&app.ids),
            fixture.session.clone(),
        );
        let (bad, unknown) = app.on_writer(move |held| -> Result<_, String> {
            let authorities = grapt_types::DeterministicAuthorities::new(&*clock, &*minting);
            let mut record = || {
                grapt_session::notice::record_context_repeated(
                    held.store_mut(),
                    &authorities,
                    &session,
                    &execution,
                )
            };
            Ok((
                record().map_err(|error| error.to_string())?.position.event,
                record().map_err(|error| error.to_string())?.position.event,
            ))
        })??;
        let newest: MessageId = "msg_after_bad_notice"
            .parse()
            .map_err(|error: grapt_types::IdError| error.to_string())?;
        promote_test_input(
            &app.inbox_gateway(),
            &fixture.session,
            &newest,
            "latest valid input",
        )?;
        let raw =
            rusqlite::Connection::open(&fixture.database).map_err(|error| error.to_string())?;
        for (event, data) in [
            (&bad, bad_data),
            (&unknown, "{\"kind\":\"future-page-kind\"}"),
        ] {
            let changed = raw
                .execute(
                    "UPDATE event SET data=?2 WHERE id=?1",
                    (event.as_str(), data),
                )
                .map_err(|error| error.to_string())?;
            assert_eq!(changed, 1, "notice fixture did not change one event");
        }
        let (latest, _) = page(&app, &fixture.session, json!({"limit":"1"}))?;
        assert_eq!(ids(&latest), vec![newest.as_str()]);
        let session = fixture.session.clone();
        let skipped = app
            .on_writer(move |held| {
                grapt_session::notice::skipped_kinds(held.store().connection(), &session)
            })?
            .map_err(|error| error.to_string())?;
        assert_eq!(
            skipped,
            vec![grapt_session::notice::SkippedKind {
                kind: "future-page-kind".into(),
                count: 1,
            }]
        );
        let refused = page(
            &app,
            &fixture.session,
            json!({"limit":"1", "cursor":latest["cursor"]["next"]}),
        )
        .err()
        .ok_or("page selecting the bad notice was served")?;
        let bad_message = format!(
            "msg_{}",
            bad.as_str().strip_prefix("evt_").ok_or("notice id")?
        );
        assert!(refused.contains(&bad_message), "{refused}");
    }
    Ok(())
}

#[tokio::test]
async fn api01_a_page_replays_each_compaction_lineage_step_once() -> Result<(), String> {
    let (mut fixture, app, _driver) = long_session("api01-lineage-work").await?;
    bind_artifacts(&mut fixture, &app)?;
    for ordinal in 1..=12u32 {
        text_step(&app, &fixture, STEPS + ordinal).await?;
        compact(&fixture, ordinal)?;
    }
    for order in ["asc", "desc"] {
        crate::continuation::recent::CHAIN_STEPS.with(|steps| steps.set(0));
        let (response, _) = page(
            &app,
            &fixture.session,
            json!({"limit":"200", "order": order}),
        )?;
        assert_eq!(
            response["data"]
                .as_array()
                .ok_or("page")?
                .iter()
                .filter(|row| row["type"] == "compaction")
                .count(),
            12
        );
        let expected = if order == "asc" { 12 } else { 0 };
        assert_eq!(
            crate::continuation::recent::CHAIN_STEPS.with(std::cell::Cell::get),
            expected,
            "API01_LINEAGE_WORK: {order} page did not reuse its cached compaction prefix"
        );
    }
    Ok(())
}

#[tokio::test]
async fn warm_lineage_cache_still_refuses_a_corrupted_retained_selection() -> Result<(), String> {
    let (mut fixture, app, _driver) = long_session("warm-cache-corrupt-selection").await?;
    bind_artifacts(&mut fixture, &app)?;
    for ordinal in 1..=3u32 {
        text_step(&app, &fixture, STEPS + ordinal).await?;
        compact(&fixture, ordinal)?;
    }
    // Warm the process-local lineage cache.
    let (warm, _) = page(
        &app,
        &fixture.session,
        json!({"limit":"50", "order":"desc"}),
    )?;
    assert_eq!(
        warm["data"]
            .as_array()
            .ok_or("warm page")?
            .iter()
            .filter(|row| row["type"] == "compaction")
            .count(),
        3
    );
    // Locate the first compaction's retained selection artifact ID from SQLite
    // and corrupt its backing object in dogfood-artifacts.
    let selection_id: String = fixture.on_writer({
        let session = fixture.session.clone();
        move |inbox| -> Result<String, String> {
            let data: String = inbox
                .store()
                .connection()
                .query_row(
                    "SELECT data FROM event WHERE aggregate_family='session' AND aggregate_id=?1
                     AND type='session.compaction.ended.2' ORDER BY seq LIMIT 1",
                    [session.as_str()],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            let value: serde_json::Value =
                serde_json::from_str(&data).map_err(|e| e.to_string())?;
            let descriptor = grapt_store::event::session_compaction::decode(&value)
                .map_err(|e| e.to_string())?;
            match descriptor.retained() {
                grapt_types::RetainedHistory::DeterministicSelection { descriptor } => {
                    Ok(descriptor.id().as_str().to_owned())
                }
                _ => Err("expected deterministic selection".into()),
            }
        }
    })??;
    let mut corrupted = 0usize;
    let mut stack = vec![fixture._scratch.0.join("dogfood-artifacts")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(&selection_id))
            {
                std::fs::write(&path, b"corrupted-selection").map_err(|e| e.to_string())?;
                corrupted += 1;
            }
        }
    }
    assert!(
        corrupted >= 1,
        "expected selection artifact {selection_id} to exist and be corrupted"
    );
    // The warm cache must detect the corrupt selection artifact and fail closed.
    let refused = page(
        &app,
        &fixture.session,
        json!({"limit":"50", "order":"desc"}),
    );
    assert!(
        refused.is_err(),
        "warm lineage cache served stale data after selection artifact corruption"
    );
    Ok(())
}

#[tokio::test]
async fn warm_lineage_cache_still_refuses_a_corrupted_assistant_artifact() -> Result<(), String> {
    let (mut fixture, app, _driver) = long_session("warm-cache-corrupt-assistant").await?;
    bind_artifacts(&mut fixture, &app)?;
    text_step(&app, &fixture, STEPS + 1).await?;
    compact(&fixture, 1)?;
    // Warm the process-local lineage cache and locate the compaction's public message ID.
    let (warm, _) = page(
        &app,
        &fixture.session,
        json!({"limit":"50", "order":"desc"}),
    )?;
    let compaction_id: MessageId = warm["data"]
        .as_array()
        .ok_or("warm page")?
        .iter()
        .find(|row| row["type"] == "compaction")
        .and_then(|row| row["id"].as_str())
        .ok_or("compaction row")?
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    // Find the assistant text artifact captured for the compacted step and corrupt it on disk.
    let assistant_artifact_id: String = fixture.on_writer({
        let session = fixture.session.clone();
        move |inbox| -> Result<String, String> {
            let mut stmt = inbox
                .store()
                .connection()
                .prepare(
                    "SELECT data FROM event WHERE aggregate_family='session' AND aggregate_id=?1
                     AND type='session.content.appended.1' ORDER BY seq DESC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([session.as_str()], |row| row.get::<_, String>(0))
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            for data in rows {
                let value: serde_json::Value =
                    serde_json::from_str(&data).map_err(|e| e.to_string())?;
                if let Ok(fact) = grapt_store::event::session_message::decode_appended(&value) {
                    if matches!(fact.item().kind(), grapt_types::ContentKind::Text) {
                        return Ok(fact.item().payload().id().as_str().to_owned());
                    }
                }
            }
            Err("no assistant content artifact found".into())
        }
    })??;
    let mut corrupted = 0usize;
    let mut stack = vec![fixture._scratch.0.join("dogfood-artifacts")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(&assistant_artifact_id))
            {
                std::fs::write(&path, b"corrupted-assistant").map_err(|e| e.to_string())?;
                corrupted += 1;
            }
        }
    }
    assert!(
        corrupted >= 1,
        "expected assistant artifact {assistant_artifact_id} to exist and be corrupted"
    );
    // A compaction-only lookup on the warm app must detect the corrupt assistant artifact.
    let refused = message_json(&app, &fixture.session, &compaction_id);
    assert!(
        refused.is_err(),
        "warm lineage cache served stale compaction row after assistant artifact corruption"
    );
    Ok(())
}

#[tokio::test]
async fn warm_lineage_cache_reprojects_after_large_tool_output_corruption() -> Result<(), String> {
    let (mut fixture, app, _driver) = long_session("warm-cache-corrupt-large-tool").await?;
    bind_artifacts(&mut fixture, &app)?;
    let tool_input: MessageId = "msg_large_tool_prompt"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &tool_input,
        "run large tool",
    )?;
    fixture.input = tool_input;
    let large_body = format!("LARGE_TOOL_MARKER_70K {}", "L".repeat(70_000));
    let (output_ref, output_artifact) = fixture.capture_output(large_body.as_bytes())?;
    let tool_artifact_id = output_ref.id().as_str().to_owned();
    let step = STEPS + 1;
    let artifacts = FilesystemArtifactStore::open(
        fixture._scratch.0.join("dogfood-artifacts"),
        crate::application::PRODUCTION_ARTIFACT_KEY.to_vec(),
        Box::new(FixedClock),
    )
    .map_err(|error| error.to_string())?;
    let mut owner = DurableAttemptOwner::elect_owned(
        app.inbox_gateway(),
        artifacts,
        Arc::new(FixedClock),
        Arc::new(CountingIds(AtomicU64::new(1000 * u64::from(step)))),
        NoLiveSubscribers,
        fixture.session.clone(),
        StepNumber::new(step).ok_or("step")?,
        None,
    )
    .await
    .map_err(|error| error.to_string())?;
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: PhysicalAttemptId::new(format!("pat_large_tool_{step}")).ok_or("attempt")?,
        })
        .await
        .map_err(|error| error.to_string())?;
    let call = ToolCallId::new("call_large_warm_cache_1").ok_or("call")?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: call.clone(),
                tool: READ_TOOL.to_owned(),
                input: "{}".to_owned(),
                execution: ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await
        .map_err(|e| e.to_string())?;
    owner
        .commit(DurableFact::ToolTerminal {
            call,
            outcome: ToolTerminalOutcome::Completed {
                output: Some(output_artifact),
            },
        })
        .await
        .map_err(|e| e.to_string())?;
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|e| e.to_string())?;
    compact(&fixture, 1)?;
    // Warm the lineage cache and confirm the large tool output snippet is present.
    let (warm, _) = page(
        &app,
        &fixture.session,
        json!({"limit":"50", "order":"desc"}),
    )?;
    let compaction_id: MessageId = warm["data"]
        .as_array()
        .ok_or("warm page")?
        .iter()
        .find(|row| row["type"] == "compaction")
        .and_then(|row| row["id"].as_str())
        .ok_or("compaction row")?
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let before = message_json(&app, &fixture.session, &compaction_id)?.ok_or("compaction")?;
    assert!(before.contains("LARGE_TOOL_MARKER_70K"), "{before}");
    corrupt_dogfood_artifact(&fixture, &tool_artifact_id, b"corrupted-large-tool-output")?;
    // Warm compaction lookup must invalidate and re-project to match cold replay
    // (no stale tool output text; unreadable notice present).
    let after = message_json(&app, &fixture.session, &compaction_id)?.ok_or("compaction")?;
    assert!(
        !after.contains("LARGE_TOOL_MARKER_70K"),
        "warm lineage cache served stale large tool output after corruption: {after}"
    );
    assert!(
        after.contains("unavailable or corrupt"),
        "expected unreadable tool output notice after corruption: {after}"
    );
    Ok(())
}

fn corrupt_dogfood_artifact(
    fixture: &Fixture,
    artifact_id: &str,
    payload: &[u8],
) -> Result<(), String> {
    let mut corrupted = 0usize;
    let mut stack = vec![fixture._scratch.0.join("dogfood-artifacts")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(artifact_id))
            {
                std::fs::write(&path, payload).map_err(|e| e.to_string())?;
                corrupted += 1;
            }
        }
    }
    if corrupted == 0 {
        return Err(format!(
            "expected artifact {artifact_id} to exist and be corrupted"
        ));
    }
    Ok(())
}
