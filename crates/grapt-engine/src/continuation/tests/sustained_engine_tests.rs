use super::*;
use grapt_types::{CompactionId, DeterministicAuthorities};

#[tokio::test]
async fn swr_d3_compaction_keeps_the_newest_complete_exchange_exact() -> Result<(), String> {
    let fixture = Fixture::new("swr-tail")?;
    fixture.record_exchange().await?;
    settled_step(&fixture, 2, 1, "working-tail").await?;
    let continuation = fixture.continuation(fixture.input.clone())?;
    let id = CompactionId::new("swr-tail").ok_or("compaction")?;
    let selected = continuation.prepare_summary("use the tool", &id, 128_000)?;
    assert!(
        selected.selection.from < selected.selection.source_head,
        "the working-tail cut must precede the newest settled exchange"
    );
    assert!(
        selected.text.contains("fixture output"),
        "the older exchange should move into the concise summary input"
    );
    super::summary_tests::commit_selection(&fixture, &selected, id)?;
    let rebuilt = continuation.request_input("use the tool", false)?;
    assert!(rebuilt.iter().any(|item| matches!(item,
        CodexInputItem::ToolCall { call, .. } if call.as_str() == "working-tail-2-0"
    )));
    assert!(rebuilt.iter().any(|item| matches!(item,
        CodexInputItem::ToolOutput { call, output, .. }
            if call.as_str() == "working-tail-2-0" && output.as_str().is_empty()
    )));
    Ok(())
}

#[tokio::test]
async fn swr_t1_legacy_failure_without_detail_does_not_invent_one() -> Result<(), String> {
    let fixture = Fixture::new("swr-early")?;
    fixture.record_exchange_state(true, true).await?;
    let request = fixture
        .continuation(fixture.input.clone())?
        .request_input("use the tool", false)?;
    let text: Vec<String> = request
        .iter()
        .filter_map(|item| match item {
            CodexInputItem::Message(message) => Some(message.content.clone()),
            CodexInputItem::ToolOutput { output, .. } => Some(output.as_str().to_owned()),
            _ => None,
        })
        .filter(|text| text.contains("Tool failed: EffectFailed"))
        .collect();
    assert_eq!(text.len(), 1, "{request:?}");
    assert!(
        !text[0].contains("Tool failed: EffectFailed\n"),
        "an early failure carried detail: {}",
        text[0]
    );
    Ok(())
}

#[tokio::test]
async fn swr_t2_legacy_non_utf8_tool_output_has_an_explicit_projection_marker() -> Result<(), String>
{
    let fixture = Fixture::new("swr-utf8")?;
    fixture
        .record_exchange_output(true, false, false, READ_TOOL, "read", &[b'a', 0xC3])
        .await?;
    let request = fixture
        .continuation(fixture.input.clone())?
        .request_input("use the tool", true)?;
    let output = request
        .iter()
        .find_map(|item| match item {
            CodexInputItem::ToolOutput { output, .. } => Some(output.as_str()),
            _ => None,
        })
        .ok_or("tool output projection is absent")?;
    assert!(output.starts_with("a�"), "{output}");
    assert!(
        output.ends_with("[tool output projection: invalid UTF-8 bytes were replaced explicitly]")
    );
    Ok(())
}

/// Create a second session in the same store, sharing the fixture's writer.
fn create_other_session(fixture: &Fixture) -> Result<SessionId, String> {
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_swr_history_other").ok_or("project")?,
        "/work/swr-history-other",
        "swr-history-other",
    )
    .map_err(|error| error.to_string())?;
    fixture.on_writer(move |inbox| {
        let ids = CountingIds(AtomicU64::new(0x7200_0000));
        let clock = FixedClock;
        let authorities = DeterministicAuthorities::new(&clock, &ids);
        grapt_session::create_session(inbox.store_mut(), &authorities, &seed, &mut [])
            .map(|created| created.session)
            .map_err(|error| format!("other session creation: {error}"))
    })?
}

/// Record one settled read call, `foreign`, as a step of `other_session`.
async fn record_foreign_settled_call(
    fixture: &Fixture,
    other_session: &SessionId,
    foreign: &ToolCallId,
) -> Result<(), String> {
    let mut other = DurableAttemptOwner::elect_owned(
        fixture.inbox()?.clone(),
        open_artifacts(&fixture.artifact_root)?,
        Arc::new(FixedClock),
        Arc::new(CountingIds(AtomicU64::new(0x7300_0000))),
        NoLiveSubscribers,
        other_session.clone(),
        StepNumber::new(1).ok_or("step")?,
        None,
    )
    .await
    .map_err(|error| format!("other owner election: {error}"))?;
    other
        .commit(DurableFact::AttemptStarted {
            attempt: PhysicalAttemptId::new("swr-history-other").ok_or("attempt")?,
        })
        .await
        .map_err(|error| format!("other attempt start: {error}"))?;
    other
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: foreign.clone(),
                tool: READ_TOOL.to_owned(),
                input: "{}".to_owned(),
                execution: ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await
        .map_err(|error| format!("other tool call: {error}"))?;
    other
        .commit(DurableFact::ToolTerminal {
            call: foreign.clone(),
            outcome: ToolTerminalOutcome::Completed { output: None },
        })
        .await
        .map_err(|error| format!("other tool terminal: {error}"))?;
    other
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|error| format!("other step terminal: {error}"))?;
    drop(other);
    Ok(())
}

#[tokio::test]
async fn swr_d1_history_lists_with_a_cursor_and_refuses_foreign_calls() -> Result<(), String> {
    let fixture = Fixture::new("swr-history-list")?;
    fixture.record_exchange().await?;
    settled_step(&fixture, 2, 32, "history-list").await?;
    let other_session = create_other_session(&fixture)?;
    let foreign = ToolCallId::new("call_from_another_session").ok_or("call")?;
    record_foreign_settled_call(&fixture, &other_session, &foreign).await?;
    let first: serde_json::Value = serde_json::from_slice(&writer_history(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        None,
        None,
        None,
    )?)
    .map_err(|error| error.to_string())?;
    assert_eq!(first["calls"].as_array().map(Vec::len), Some(32));
    let cursor = first["nextCursor"].as_u64().ok_or("next cursor")?;
    let second: serde_json::Value = serde_json::from_slice(&writer_history(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        None,
        Some(cursor),
        None,
    )?)
    .map_err(|error| error.to_string())?;
    assert_eq!(second["calls"].as_array().map(Vec::len), Some(1));
    assert!(second["nextCursor"].is_null());
    let foreign_visible: serde_json::Value = serde_json::from_slice(&writer_history(
        fixture.inbox()?,
        fixture.artifacts()?,
        &other_session,
        Some(&foreign),
        None,
        None,
    )?)
    .map_err(|error| error.to_string())?;
    assert_eq!(foreign_visible["call"], foreign.as_str());
    let continuation = fixture.continuation(fixture.input.clone())?;
    let refusal = writer_history(
        continuation.test_gateway(),
        &continuation.artifacts,
        &continuation.session,
        Some(&foreign),
        None,
        Some(0),
    )
    .err()
    .ok_or("foreign call was accepted")?;
    // A call this session never recorded is told how to find a real one.
    assert_eq!(
        refusal,
        format!("no settled call {foreign} in this session; list calls with {{}} to find one")
    );
    Ok(())
}

#[tokio::test]
async fn swr_d4_history_shows_a_corrupt_output_as_unreadable_after_restart() -> Result<(), String> {
    let mut fixture = Fixture::new("swr-history-corrupt")?;
    let reference = fixture.record_exchange().await?;
    let identity = reference.id().as_str();
    let prefix = identity.get(..2).ok_or("artifact identity had no shard")?;
    let object = fixture
        .artifact_root
        .join("objects")
        .join(prefix)
        .join(identity);
    fixture.close();
    std::fs::write(object, b"corrupt output").map_err(|error| error.to_string())?;
    let continuation = fixture.reopen(fixture.input.clone())?;
    let corrupt = ToolCallId::new("call_d2a_read").ok_or("call")?;
    let listed: serde_json::Value = serde_json::from_slice(&writer_history(
        continuation.test_gateway(),
        &continuation.artifacts,
        &continuation.session,
        None,
        None,
        None,
    )?)
    .map_err(|error| error.to_string())?;
    assert_eq!(listed["calls"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        listed["calls"][0]["outputBytes"].as_u64(),
        Some(reference.length())
    );
    let fetched = writer_history(
        continuation.test_gateway(),
        &continuation.artifacts,
        &continuation.session,
        Some(&corrupt),
        None,
        None,
    )?;
    assert!(String::from_utf8_lossy(&fetched).contains("unavailable or corrupt"));
    Ok(())
}

#[tokio::test]
async fn swr_d1_history_list_skips_a_malformed_terminal() -> Result<(), String> {
    let fixture = Fixture::new("swr-history-list-corrupt")?;
    fixture.record_exchange().await?;
    append_malformed_session_event(
        &fixture,
        "evt_swr_malformed_terminal",
        "session.tool.terminal",
        1,
    )?;
    let changed = rusqlite::Connection::open(&fixture.database)
        .map_err(|error| error.to_string())?
        .execute(
            "UPDATE event SET data = ?2 WHERE id = ?1",
            ("evt_swr_malformed_terminal", "{"),
        )
        .map_err(|error| error.to_string())?;
    if changed != 1 {
        return Err("malformed terminal JSON fixture was not found".to_owned());
    }
    let listed: serde_json::Value = serde_json::from_slice(&writer_history(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        None,
        None,
        None,
    )?)
    .map_err(|error| error.to_string())?;
    assert_eq!(listed["calls"].as_array().map(Vec::len), Some(1));
    Ok(())
}

#[tokio::test]
async fn swr_d2_history_pages_exact_model_visible_output_on_utf8_boundaries() -> Result<(), String>
{
    let mut fixture = Fixture::new("swr-history-output")?;
    let output = format!("{}é-tail", "a".repeat(65_535));
    fixture
        .record_exchange_output(true, false, false, READ_TOOL, "read", output.as_bytes())
        .await?;
    let call = ToolCallId::new("call_d2a_read").ok_or("call")?;
    let first: serde_json::Value = serde_json::from_slice(&writer_history(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        Some(&call),
        None,
        Some(0),
    )?)
    .map_err(|error| error.to_string())?;
    assert_eq!(first["content"].as_str().map(str::len), Some(65_535));
    assert_eq!(first["nextOffset"].as_u64(), Some(65_535));
    assert_eq!(
        first["totalBytes"].as_u64(),
        u64::try_from(output.len()).ok()
    );
    fixture.close();
    let continuation = fixture.reopen(fixture.input.clone())?;
    let second: serde_json::Value = serde_json::from_slice(&writer_history(
        continuation.test_gateway(),
        &continuation.artifacts,
        &continuation.session,
        Some(&call),
        None,
        Some(65_535),
    )?)
    .map_err(|error| error.to_string())?;
    assert_eq!(second["content"].as_str(), Some("é-tail"));
    assert!(second["nextOffset"].is_null());
    assert!(writer_history(
        continuation.test_gateway(),
        &continuation.artifacts,
        &continuation.session,
        Some(&call),
        None,
        Some(65_536),
    )
    .err()
    .is_some_and(|error| error.contains("UTF-8 boundary")));
    Ok(())
}
