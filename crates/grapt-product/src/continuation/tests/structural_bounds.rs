//! SC-COMPACT-01 fix 1: the structural bounds at their production values.
//! Tokens trigger compaction; the row bounds and the declared-bytes backstop
//! only catch what tokens cannot see. Every boundary here is the production
//! constant, never a testkit value.

use grapt_runtime::AttemptPlan;

use super::sustained_defects::{
    append_malformed_session_event, assert_structural_refusal, product_plan, settled_step,
    step_owner,
};
use super::*;

/// Settle tiny calls in Steps of at most 32 until the window holds `total`
/// calls, counting the recorded exchange's one call.
async fn settle_to(fixture: &Fixture, total: usize, label: &str) -> Result<(), String> {
    let mut held = 1;
    let mut step = 2;
    while held < total {
        let calls = (total - held).min(32);
        settled_step(fixture, step, calls, label).await?;
        held += calls;
        step += 1;
    }
    Ok(())
}

/// A plan over the fixture's current input with the model window `tokens`.
fn plan_with_window(
    fixture: &Fixture,
    tokens: u64,
) -> Result<crate::production::ProductPlan, String> {
    let targets = crate::production::tests::projection_targets_with_window(
        grapt_provider::ProtocolFamily::ChatGptCodex,
        tokens,
    )?;
    let first = targets.issue().map_err(|error| error.to_string())?;
    Ok(crate::production::ProductPlan::new(
        crate::production::PlanRoute {
            family: grapt_provider::ProtocolFamily::ChatGptCodex,
            first_target: Some(first),
            targets,
        },
        "use the tool".to_owned(),
        grapt_provider::PromptCacheKey::for_session(&fixture.session)
            .map_err(|error| error.to_string())?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        fixture.continuation(fixture.input.clone())?,
        StepNumber::new(1).ok_or("step")?,
    ))
}

/// W1: 200 small calls, far under the token threshold, are no reason to
/// compact (the old 128-call bound compacted at the 129th); the same window
/// under a model window it fills compacts on the token threshold.
#[tokio::test]
async fn w1_two_hundred_small_calls_compact_only_on_tokens() -> Result<(), String> {
    let fixture = Fixture::new("fix1-w1")?;
    fixture.record_exchange().await?;
    settle_to(&fixture, 200, "w1").await?;
    let step = StepNumber::new(1).ok_or("step")?;
    let mut plan = plan_with_window(&fixture, 128_000)?;
    let planned = plan
        .plan(step, 1, grapt_runtime::HistoryGeneration::new(1))
        .map_err(|refusal| format!("200 small calls refused: {}", refusal.detail))?;
    assert_eq!(plan.context_admission(&planned), Ok(None));
    let mut tight = plan_with_window(&fixture, 1_000)?;
    let planned = tight
        .plan(step, 1, grapt_runtime::HistoryGeneration::new(1))
        .map_err(|refusal| format!("the tight window refused to plan: {}", refusal.detail))?;
    assert_eq!(
        tight.context_admission(&planned),
        Ok(Some(grapt_types::CompactionTrigger::PolicyThreshold)),
        "the token threshold no longer compacts"
    );
    Ok(())
}

/// Exactly the tool-call page bound plans and builds; one call more is the
/// structural refusal.
#[tokio::test]
async fn the_tool_call_page_bound_plans_and_one_more_is_structural() -> Result<(), String> {
    let fixture = Fixture::new("fix1-calls-at-bound")?;
    fixture.record_exchange().await?;
    settle_to(&fixture, MAX_CONTINUATION_ROWS, "at").await?;
    let continuation = fixture.continuation(fixture.input.clone())?;
    continuation
        .request_input("use the tool", true)
        .map_err(|error| format!("{MAX_CONTINUATION_ROWS} calls refused: {error}"))?;
    let mut plan = product_plan(&fixture, fixture.input.clone(), "use the tool")?;
    plan.plan(
        StepNumber::new(1).ok_or("step")?,
        1,
        grapt_runtime::HistoryGeneration::new(1),
    )
    .map_err(|refusal| format!("the bound itself compacted: {}", refusal.detail))?;

    settled_step(&fixture, 1_000, 1, "over").await?;
    let mut plan = product_plan(&fixture, fixture.input.clone(), "use the tool")?;
    assert_structural_refusal(&mut plan)
}

/// Exactly the promoted page bound of inputs plans and builds; the
/// first-over case is `swr_c1_promoted_inputs_compact_before_the_page_bound`.
#[tokio::test]
async fn the_promoted_page_bound_plans() -> Result<(), String> {
    let fixture = Fixture::new("fix1-users-at-bound")?;
    let mut last = None;
    for index in 0..MAX_CONTINUATION_ROWS {
        let input = format!("msg_fix1_user_{index:04}")
            .parse::<MessageId>()
            .map_err(|error| error.to_string())?;
        promote_test_input(
            fixture.inbox()?,
            &fixture.session,
            &input,
            &format!("prompt {index}"),
        )?;
        last = Some(input);
    }
    let last = last.ok_or("no input")?;
    let prompt = format!("prompt {}", MAX_CONTINUATION_ROWS - 1);
    settled_step(&fixture, 1, 1, "users-at").await?;
    fixture
        .continuation(last.clone())?
        .request_input(&prompt, false)
        .map_err(|error| format!("{MAX_CONTINUATION_ROWS} inputs refused: {error}"))?;
    let mut plan = product_plan(&fixture, last, &prompt)?;
    plan.plan(
        StepNumber::new(1).ok_or("step")?,
        1,
        grapt_runtime::HistoryGeneration::new(1),
    )
    .map(|_| ())
    .map_err(|refusal| format!("the promoted bound itself compacted: {}", refusal.detail))
}

/// Many large artifacts: every call's output declares 64 KiB, 64 MiB over
/// the window. The request refuses into a structural compaction having
/// fetched no more than the request byte bound plus one artifact.
#[tokio::test]
async fn many_large_outputs_refuse_before_their_payloads_are_read() -> Result<(), String> {
    const OUTPUT_BYTES: usize = 64 * 1024;
    let fixture = Fixture::new("fix1-many-large")?;
    fixture.record_exchange().await?;
    let output = "x".repeat(OUTPUT_BYTES);
    let mut held = 1;
    let mut step = 2;
    while held < MAX_CONTINUATION_ROWS {
        let calls = (MAX_CONTINUATION_ROWS - held).min(32);
        let mut owner = step_owner(&fixture, step).await?;
        for index in 0..calls {
            let call = ToolCallId::new(format!("large-{step}-{index}")).ok_or("call")?;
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
                .map_err(|error| error.to_string())?;
            let captured = owner
                .capture_hosted_output(&output)
                .map_err(|error| error.to_string())?;
            owner
                .commit(DurableFact::ToolTerminal {
                    call,
                    outcome: ToolTerminalOutcome::Completed {
                        output: Some(captured),
                    },
                })
                .await
                .map_err(|error| error.to_string())?;
        }
        owner
            .commit(DurableFact::StepEnded {
                finish: FinishReason::ToolCalls,
            })
            .await
            .map_err(|error| error.to_string())?;
        held += calls;
        step += 1;
    }
    let continuation = fixture.continuation(fixture.input.clone())?;
    FETCHED_BYTES.with(|fetched| fetched.set(0));
    let refused = continuation.request_input("use the tool", true);
    let fetched = FETCHED_BYTES.with(|fetched| fetched.get());
    assert!(
        refused.is_err(),
        "64 MiB of declared output produced a request"
    );
    assert!(
        fetched <= MAX_CONTEXT_BYTES + MAX_CODEX_TOOL_TEXT_BYTES,
        "the refused request fetched {fetched} bytes"
    );
    let mut plan = product_plan(&fixture, fixture.input.clone(), "use the tool")?;
    assert_structural_refusal(&mut plan)
}

/// The tool probe counts exactly what the tool-call page reads, malformed
/// rows included. At 1024 settled calls every other probe is still in
/// bound, so one malformed tool row past them is the tool probe's alone: it
/// must ask for a structural compaction rather than leave the page read to
/// refuse.
#[tokio::test]
async fn the_tool_probe_counts_a_malformed_row_past_the_page_bound() -> Result<(), String> {
    let fixture = Fixture::new("fix1-tool-probe")?;
    fixture.record_exchange().await?;
    settle_to(&fixture, MAX_CONTINUATION_ROWS, "probe").await?;
    let mut plan = product_plan(&fixture, fixture.input.clone(), "use the tool")?;
    plan.plan(
        StepNumber::new(1).ok_or("step")?,
        1,
        grapt_runtime::HistoryGeneration::new(1),
    )
    .map_err(|refusal| format!("the bound itself compacted: {}", refusal.detail))?;
    append_malformed_session_event(
        &fixture,
        "evt_fix1_malformed_tool",
        "session.content.appended",
        1,
    )?;
    let mut plan = product_plan(&fixture, fixture.input.clone(), "use the tool")?;
    assert_structural_refusal(&mut plan)
}

/// History past the read bounds is summarized from its NEWEST window: the cut
/// sits near the head and the exact tail is small, where the oldest-prefix
/// choice cut near the start and left the whole rest retained. The oldest
/// rows leave the quote, as a prior-art compactor drops the oldest item of an
/// input that does not fit.
#[tokio::test]
async fn history_past_the_read_bounds_summarizes_its_newest_window() -> Result<(), String> {
    let fixture = Fixture::new("fix1-newest-window")?;
    fixture.record_exchange().await?;
    settle_to(&fixture, MAX_CONTINUATION_ROWS + 256, "newest").await?;
    let id = grapt_types::CompactionId::new("cmp_newest_window").ok_or("compaction id")?;
    let mut continuation = fixture.continuation(fixture.input.clone())?;
    // A 40k-token window leaves the quote about 23 KB: far under the history.
    let oldest = continuation.prepare_summary("use the tool", &id, 40_000)?;
    let floor = continuation
        .summary_window_floor()
        .map_err(|error| error.to_string())?
        .ok_or("a history past the read bounds has a window floor")?;
    continuation.set_summary_floor(Some(floor));
    let newest = continuation.prepare_summary("use the tool", &id, 40_000)?;
    assert!(
        newest.selection.from > oldest.selection.from,
        "the newest window cut at {} not past the oldest-prefix cut {}",
        newest.selection.from,
        oldest.selection.from
    );
    assert!(newest.selection.from >= floor.value());
    // What stays exact after the cut is what lies between it and the head.
    let tail = |prepared: &super::super::summarization::SummaryPreparation| {
        prepared.selection.source_head - prepared.selection.from
    };
    assert!(
        tail(&newest) < tail(&oldest),
        "the exact tail spans {} rows against {}",
        tail(&newest),
        tail(&oldest)
    );
    assert!(
        newest.text.len() <= 40_000 - 16_384,
        "the quote exceeds its budget"
    );
    assert!(newest.removed_bytes > 0);
    Ok(())
}

/// Five 900 KiB external/MCP outputs in one exchange total 4.5 MiB raw,
/// exceeding the 4 MiB request ceiling, yet their projected inline previews
/// total <= 160 KiB. The pre-projection structural SQL guard must charge the
/// bounded preview size for previewed external tools so the exchange succeeds.
#[tokio::test]
async fn five_900kib_mcp_outputs_in_one_exchange_succeed_under_preview_budget() -> Result<(), String>
{
    const OUTPUT_BYTES: usize = 900 * 1024;
    let fixture = Fixture::new("fix1-five-mcp-900k")?;
    fixture.record_exchange().await?;
    let payload = "m".repeat(OUTPUT_BYTES);
    let mut owner = step_owner(&fixture, 2).await?;
    for index in 0..5 {
        let call = ToolCallId::new(format!("mcp-900k-{index}")).ok_or("call")?;
        owner
            .commit(DurableFact::Fragment {
                fragment: Box::new(AttemptFragment::ToolCalled {
                    call: call.clone(),
                    tool: "mcp_demo_search".to_owned(),
                    input: "{}".to_owned(),
                    execution: ToolExecution::Local,
                    state: AdapterState::none(),
                }),
            })
            .await
            .map_err(|error| error.to_string())?;
        let captured = owner
            .capture_hosted_output(&payload)
            .map_err(|error| error.to_string())?;
        owner
            .commit(DurableFact::ToolTerminal {
                call,
                outcome: ToolTerminalOutcome::Completed {
                    output: Some(captured),
                },
            })
            .await
            .map_err(|error| error.to_string())?;
    }
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|error| error.to_string())?;

    let continuation = fixture.continuation(fixture.input.clone())?;
    let items = continuation
        .request_input("use the tool", true)
        .map_err(|error| format!("five 900 KiB MCP outputs were refused: {error}"))?;
    let mcp_outputs: Vec<&CodexToolText> = items
        .iter()
        .filter_map(|item| match item {
            CodexInputItem::ToolOutput { call, output, .. }
                if call.as_str().starts_with("mcp-900k-") =>
            {
                Some(output)
            }
            _ => None,
        })
        .collect();
    assert_eq!(mcp_outputs.len(), 5);
    for output in mcp_outputs {
        assert!(output.as_str().len() <= 32 * 1024);
    }
    Ok(())
}

/// Appending a 1 KiB hook note onto an accepted 1,048,064-byte MCP result
fn capture_secret_mcp_artifact(
    artifacts: &FilesystemArtifactStore,
    bytes: &[u8],
) -> Result<ToolTerminalArtifact, String> {
    let bound = CaptureBound::new(grapt_runtime::TOOL_ARTIFACT_MAX_BYTES, 64 * 1024)
        .ok_or("capture bound")?;
    let captured = artifacts
        .capture(
            Cursor::new(bytes),
            bound,
            ArtifactKind::CapturedOutput,
            Sensitivity::SecretBearing,
        )
        .map_err(|error| error.to_string())?;
    assert!(captured.disposition().is_complete());
    let read_budget =
        grapt_store::artifact::ReadBudget::new(grapt_runtime::TOOL_ARTIFACT_MAX_BYTES)
            .ok_or("budget")?;
    let fetched = artifacts
        .fetch(captured.reference(), 0, read_budget)
        .map_err(|error| error.to_string())?;
    assert_eq!(fetched.bytes(), bytes);
    ToolTerminalArtifact::new(captured.reference().clone(), captured.disposition())
        .ok_or_else(|| "terminal artifact".to_owned())
}

async fn commit_mcp_call(
    owner: &mut impl grapt_runtime::AttemptOwner,
    call: &ToolCallId,
    outcome: ToolTerminalOutcome,
) -> Result<(), String> {
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: call.clone(),
                tool: "mcp_demo_search".to_owned(),
                input: "{}".to_owned(),
                execution: ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await
        .map_err(|error| error.to_string())?;
    owner
        .commit(DurableFact::ToolTerminal {
            call: call.clone(),
            outcome,
        })
        .await
        .map_err(|error| error.to_string())
}

fn read_all_public_history_pages(
    fixture: &Fixture,
    call: &ToolCallId,
) -> Result<(String, usize), String> {
    let inbox = fixture.inbox()?;
    let artifacts = fixture.artifacts()?;
    let mut offset = Some(0u64);
    let mut collected = String::new();
    let mut pages = 0usize;
    let mut expected_total = None;
    while let Some(current) = offset {
        let raw = writer_history(
            inbox,
            artifacts,
            &fixture.session,
            Some(call),
            None,
            Some(current),
        )?;
        let page: serde_json::Value =
            serde_json::from_slice(&raw).map_err(|error| error.to_string())?;
        let total = page["totalBytes"]
            .as_u64()
            .ok_or("history page missing totalBytes")?;
        if let Some(prev) = expected_total {
            assert_eq!(prev, total);
        } else {
            expected_total = Some(total);
        }
        let content = page["content"]
            .as_str()
            .ok_or("history page missing content")?;
        collected.push_str(content);
        pages += 1;
        offset = page["nextOffset"].as_u64();
    }
    assert_eq!(
        Some(collected.len() as u64),
        expected_total,
        "paged public history length must equal totalBytes"
    );
    Ok((collected, pages))
}

/// Appending a 1 KiB hook note onto an accepted 1,048,064-byte MCP result
/// (both success and refusal) must preserve EVERY accepted MCP byte intact in
/// the complete durable artifact, read cleanly across offset pages via the
/// real public `history` tool, AND replay cleanly with status prefixes
/// projected under 32 KiB.
#[tokio::test]
async fn near_cap_mcp_output_with_hook_note_survives_history_and_replay() -> Result<(), String> {
    let fixture = Fixture::new("fix1-mcp-hook-near-cap")?;
    fixture.record_exchange().await?;
    let raw_success = format!("MCP_OK_HEAD_{}_MCP_OK_TAIL", "m".repeat(1_048_040));
    let raw_refusal = format!("MCP_ERR_HEAD_{}_MCP_ERR_TAIL", "e".repeat(1_048_038));
    assert_eq!(
        (raw_success.len(), raw_refusal.len()),
        (1_048_064, 1_048_064)
    );
    let hook_note = format!("HOOK_MARKER_{}", "h".repeat(1012));

    let annotated_success = crate::tools::annotate_success_output(
        raw_success.as_bytes().to_vec(),
        std::slice::from_ref(&hook_note),
        false,
    )?;
    let annotated_refusal = crate::tools::annotate_failure_detail(
        raw_refusal.clone(),
        std::slice::from_ref(&hook_note),
    );
    assert!(annotated_success.starts_with(raw_success.as_bytes()));
    assert!(annotated_refusal.starts_with(&raw_refusal));
    assert!(annotated_success.len() > 1_048_576 && annotated_refusal.len() > 1_048_576);

    let artifacts = fixture.artifacts()?;
    let ok_artifact = capture_secret_mcp_artifact(artifacts, &annotated_success)?;
    let err_artifact = capture_secret_mcp_artifact(artifacts, annotated_refusal.as_bytes())?;

    let mut owner = step_owner(&fixture, 2).await?;
    let ok_call = ToolCallId::new("mcp-near-cap-ok").ok_or("ok call")?;
    let err_call = ToolCallId::new("mcp-near-cap-err").ok_or("err call")?;
    commit_mcp_call(
        &mut owner,
        &ok_call,
        ToolTerminalOutcome::Completed {
            output: Some(ok_artifact),
        },
    )
    .await?;
    commit_mcp_call(
        &mut owner,
        &err_call,
        ToolTerminalOutcome::Failed {
            reason: grapt_types::ToolFailureReason::EffectFailed,
            detail: Some(err_artifact),
        },
    )
    .await?;
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|error| error.to_string())?;

    let (paged_ok, ok_pages) = read_all_public_history_pages(&fixture, &ok_call)?;
    assert!(
        ok_pages > 1,
        "expected multiple 64 KiB public history pages"
    );
    assert_eq!(paged_ok.as_bytes(), annotated_success.as_slice());

    let (paged_err, err_pages) = read_all_public_history_pages(&fixture, &err_call)?;
    assert!(
        err_pages > 1,
        "expected multiple 64 KiB public history pages"
    );
    assert!(paged_err.starts_with("Tool failed: EffectFailed\n"));
    assert!(paged_err.ends_with(&annotated_refusal));

    let items = fixture
        .continuation(fixture.input.clone())?
        .request_input("use the tool", true)
        .map_err(|error| format!("replay refused near-cap MCP outputs: {error}"))?;
    for (expected_call, expected_error) in [(&ok_call, false), (&err_call, true)] {
        let projected = items
            .iter()
            .find_map(|item| match item {
                CodexInputItem::ToolOutput {
                    call,
                    output,
                    is_error,
                } if call == expected_call => Some((output, *is_error)),
                _ => None,
            })
            .ok_or("replayed MCP output missing")?;
        assert_eq!(projected.1, expected_error);
        assert!(projected.0.as_str().len() <= 32 * 1024);
    }
    Ok(())
}

/// A 1,000,003-byte JSON-expanding or quote-heavy MCP result plus a 2-byte
/// hook note must not expand via JSON re-serialization past
/// `TOOL_ARTIFACT_MAX_BYTES`, and must read cleanly through public `history`.
#[tokio::test]
async fn json_expanding_mcp_output_with_hook_note_fits_cap_and_reads_via_history(
) -> Result<(), String> {
    let fixture = Fixture::new("fix2-mcp-json-expand")?;
    fixture.record_exchange().await?;
    let expanding_json = format!("[{}1]", "1e9,".repeat(250_000));
    let quote_heavy = format!("\"{}\"", "\\\"".repeat(500_000) + "x");
    assert_eq!(expanding_json.len(), 1_000_003);
    assert_eq!(quote_heavy.len(), 1_000_003);
    let note = "ok".to_owned();

    let annotated_expanding = crate::tools::annotate_success_output(
        expanding_json.as_bytes().to_vec(),
        std::slice::from_ref(&note),
        false,
    )?;
    assert!(
        annotated_expanding.len() <= grapt_runtime::TOOL_ARTIFACT_MAX_BYTES as usize,
        "expanding JSON MCP result exceeded TOOL_ARTIFACT_MAX_BYTES: {}",
        annotated_expanding.len()
    );
    assert!(annotated_expanding.starts_with(expanding_json.as_bytes()));

    let annotated_quotes = crate::tools::annotate_success_output(
        quote_heavy.as_bytes().to_vec(),
        std::slice::from_ref(&note),
        false,
    )?;
    assert!(
        annotated_quotes.len() <= grapt_runtime::TOOL_ARTIFACT_MAX_BYTES as usize,
        "quote-heavy MCP result exceeded TOOL_ARTIFACT_MAX_BYTES: {}",
        annotated_quotes.len()
    );

    let artifacts = fixture.artifacts()?;
    let exp_artifact = capture_secret_mcp_artifact(artifacts, &annotated_expanding)?;
    let quote_artifact = capture_secret_mcp_artifact(artifacts, &annotated_quotes)?;

    let mut owner = step_owner(&fixture, 2).await?;
    let exp_call = ToolCallId::new("mcp-json-expand").ok_or("exp call")?;
    let quote_call = ToolCallId::new("mcp-quote-heavy").ok_or("quote call")?;
    commit_mcp_call(
        &mut owner,
        &exp_call,
        ToolTerminalOutcome::Completed {
            output: Some(exp_artifact),
        },
    )
    .await?;
    commit_mcp_call(
        &mut owner,
        &quote_call,
        ToolTerminalOutcome::Completed {
            output: Some(quote_artifact),
        },
    )
    .await?;
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|error| error.to_string())?;

    let (paged_exp, exp_pages) = read_all_public_history_pages(&fixture, &exp_call)?;
    assert!(exp_pages > 1);
    assert_eq!(paged_exp.as_bytes(), annotated_expanding.as_slice());

    let (paged_quote, quote_pages) = read_all_public_history_pages(&fixture, &quote_call)?;
    assert!(quote_pages > 1);
    assert_eq!(paged_quote.as_bytes(), annotated_quotes.as_slice());
    Ok(())
}

/// 120 × 900 KiB (~105 MiB raw) external/MCP outputs stay bounded in projected
/// request context (<= 32 KiB each, <= 4 MiB total) because each previewed
/// terminal is projected immediately at read time rather than aggregated raw.
#[tokio::test]
async fn one_hundred_twenty_900kib_mcp_outputs_stay_bounded_in_projected_request(
) -> Result<(), String> {
    const OUTPUT_BYTES: usize = 900 * 1024;
    const COUNT: usize = 120;
    let fixture = Fixture::new("fix1-120-mcp-900k")?;
    fixture.record_exchange().await?;
    let payload = "m".repeat(OUTPUT_BYTES);
    let shared_artifact = capture_secret_mcp_artifact(fixture.artifacts()?, payload.as_bytes())?;

    let mut remaining = COUNT;
    let mut step = 2u32;
    let mut index = 0usize;
    while remaining > 0 {
        let batch = remaining.min(30);
        let mut owner = step_owner(&fixture, step).await?;
        for _ in 0..batch {
            let call = ToolCallId::new(format!("mcp-120-{index:03}")).ok_or("call")?;
            commit_mcp_call(
                &mut owner,
                &call,
                ToolTerminalOutcome::Completed {
                    output: Some(shared_artifact.clone()),
                },
            )
            .await?;
            index += 1;
        }
        owner
            .commit(DurableFact::StepEnded {
                finish: FinishReason::ToolCalls,
            })
            .await
            .map_err(|error| error.to_string())?;
        remaining -= batch;
        step += 1;
    }

    let projected = super::recent::on_fixture(&fixture, |inbox, artifacts, session| {
        let calls = stored_calls(inbox.store(), session, artifacts, None, None)?;
        stored_outputs_projected(inbox.store(), session, artifacts, None, None, &calls)
    })??;
    let mcp_projected: Vec<&StoredOutput> = projected
        .iter()
        .filter(|entry| entry.call.as_str().starts_with("mcp-120-"))
        .collect();
    assert_eq!(mcp_projected.len(), COUNT);
    let total_held: usize = mcp_projected
        .iter()
        .map(|entry| entry.output.as_str().len())
        .sum();
    assert!(total_held <= MAX_CONTEXT_BYTES);
    assert!(mcp_projected
        .iter()
        .all(|e| e.output.as_str().len() <= 32 * 1024));

    let items = fixture
        .continuation(fixture.input.clone())?
        .request_input("use the tool", true)
        .map_err(|error| format!("120 × 900 KiB MCP outputs refused: {error}"))?;
    let count = items
        .iter()
        .filter(|item| {
            matches!(
                item,
                CodexInputItem::ToolOutput { call, output, .. }
                    if call.as_str().starts_with("mcp-120-") && output.as_str().len() <= 32 * 1024
            )
        })
        .count();
    assert_eq!(count, COUNT);
    Ok(())
}

/// After a compaction that did not fit, history still past the read bounds
/// runs the next input as a trimmed request from the newest window those
/// bounds serve, not as another compaction.
#[tokio::test]
async fn a_trimmed_retry_past_the_read_bounds_plans_instead_of_compacting() -> Result<(), String> {
    let fixture = Fixture::new("fix1-trim-past-bounds")?;
    fixture.record_exchange().await?;
    settle_to(&fixture, MAX_CONTINUATION_ROWS, "at").await?;
    settled_step(&fixture, 1_000, 1, "over").await?;
    let mut ordinary = product_plan(&fixture, fixture.input.clone(), "use the tool")?;
    assert_structural_refusal(&mut ordinary)?;

    // The next input, after a compaction that did not fit ended the last.
    let next: MessageId = "msg_trim_past_bounds_next"
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    promote_test_input(fixture.inbox()?, &fixture.session, &next, "carry on")?;
    let registry = super::super::compaction_recovery::Registry::default();
    registry.did_not_fit(&fixture.session);
    let targets = crate::production::tests::projection_targets_with_window(
        grapt_provider::ProtocolFamily::ChatGptCodex,
        1_000_000,
    )?;
    let first = targets.issue().map_err(|error| error.to_string())?;
    let mut plan = crate::production::ProductPlan::new(
        crate::production::PlanRoute {
            family: grapt_provider::ProtocolFamily::ChatGptCodex,
            first_target: Some(first),
            targets,
        },
        "carry on".to_owned(),
        grapt_provider::PromptCacheKey::for_session(&fixture.session)
            .map_err(|error| error.to_string())?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        fixture
            .continuation(next)?
            .with_compaction_recovery(registry),
        StepNumber::new(1).ok_or("step")?,
    );
    plan.plan(
        StepNumber::new(1).ok_or("step")?,
        1,
        grapt_runtime::HistoryGeneration::new(1),
    )
    .map_err(|refusal| format!("the trimmed retry compacted again: {}", refusal.detail))?;
    Ok(())
}

fn screenshot_receipt(raw_pad: usize) -> Result<String, String> {
    use base64::Engine as _;
    let mut png = Vec::new();
    ::image::DynamicImage::new_rgb8(8, 6)
        .write_to(
            &mut std::io::Cursor::new(&mut png),
            ::image::ImageFormat::Png,
        )
        .map_err(|e| e.to_string())?;
    let end = png.split_off(png.len() - 12);
    let payload = [b"note\0".as_slice(), &vec![b'x'; raw_pad]].concat();
    let len = u32::try_from(payload.len()).map_err(|e| e.to_string())?;
    png.extend_from_slice(&len.to_be_bytes());
    let checksum = crc32fast::hash(&[b"tEXt".as_slice(), &payload].concat());
    png.extend_from_slice(b"tEXt");
    png.extend_from_slice(&payload);
    png.extend_from_slice(&checksum.to_be_bytes());
    png.extend_from_slice(&end);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
    Ok(format!(
        "{{\"kind\":\"secode-image-v1\",\"data\":\"{encoded}\",\"mime\":\"image/png\",\"width\":8,\"height\":6,\"detail\":\"high\"}}"
    ))
}

async fn commit_local_tool_step(
    fixture: &Fixture,
    step: u32,
    count: usize,
    tool: &str,
    label: &str,
    artifact: &grapt_types::ToolTerminalArtifact,
) -> Result<u64, String> {
    let mut owner = step_owner(fixture, step).await?;
    for index in 0..count {
        let call = ToolCallId::new(format!("{label}-{step}-{index}")).ok_or("call")?;
        owner
            .commit(DurableFact::Fragment {
                fragment: Box::new(AttemptFragment::ToolCalled {
                    call: call.clone(),
                    tool: tool.to_owned(),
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
                    output: Some(artifact.clone()),
                },
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|e| e.to_string())?;
    let session = fixture.session.clone();
    let opened: i64 = fixture.on_writer(move |inbox| {
        inbox
            .store()
            .connection()
            .query_row(
                "SELECT MAX(seq) FROM event WHERE aggregate_family = 'session'
                 AND aggregate_id = ?1
                 AND type IN ('session.assistant-message.opened.1','session.assistant-message.opened.2')",
                [session.as_str()],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())
    })??;
    u64::try_from(opened).map_err(|e| e.to_string())
}

async fn commit_view_image_step(
    fixture: &Fixture,
    step: u32,
    count: usize,
    label: &str,
    artifact: &grapt_types::ToolTerminalArtifact,
) -> Result<u64, String> {
    commit_local_tool_step(fixture, step, count, "view_image", label, artifact).await
}

fn image_plan(
    fixture: &Fixture,
    tokens: u64,
    slot: &admission::DiagnosisSlot,
) -> Result<
    (
        crate::production::ProductPlan,
        Arc<dyn crate::target_authority::ProductTargetAuthority>,
    ),
    String,
> {
    let family = grapt_provider::ProtocolFamily::ChatGptCodex;
    let targets =
        crate::production::tests::projection_targets_with_window_and_images(family, tokens, true)?;
    let first = targets.issue().map_err(|e| e.to_string())?;
    let plan = crate::production::ProductPlan::new(
        crate::production::PlanRoute {
            family,
            first_target: Some(first),
            targets: Arc::clone(&targets),
        },
        "use the tool".to_owned(),
        grapt_provider::PromptCacheKey::for_session(&fixture.session).map_err(|e| e.to_string())?,
        Arc::new(grapt_extensions::mcp::PublishedTools::default()),
        fixture
            .continuation(fixture.input.clone())?
            .with_coverage(slot.clone()),
        StepNumber::new(1).ok_or("step")?,
    )
    .with_admission_diagnosis(slot.clone());
    Ok((plan, targets))
}

/// Six high-detail ~600 KB base64 screenshots across two steps admit cleanly on
/// an image-capable 200k-window target without triggering `StructuralBound`;
/// pushing images past `MAX_CONTEXT_IMAGE_BYTES` (16 MiB) triggers
/// `StructuralBound` independently of the 4 MiB text budget.
#[tokio::test]
async fn six_screenshots_admit_and_image_budget_triggers_independently() -> Result<(), String> {
    let fixture = Fixture::new("fix-img-budget")?;
    fixture.record_exchange().await?;
    let receipt = screenshot_receipt(520_000)?;
    assert!(receipt.len() > 680_000);
    let artifact = capture_secret_mcp_artifact(fixture.artifacts()?, receipt.as_bytes())?;
    commit_view_image_step(&fixture, 2, 3, "shot", &artifact).await?;
    commit_view_image_step(&fixture, 3, 3, "shot", &artifact).await?;

    let slot = admission::DiagnosisSlot::default();
    let (mut plan, _) = image_plan(&fixture, 200_000, &slot)?;
    let step = StepNumber::new(4).ok_or("step")?;
    let planned = plan
        .plan(step, 1, grapt_runtime::HistoryGeneration::new(1))
        .map_err(|r| format!("6 screenshots refused: {}", r.detail))?;
    assert_eq!(plan.context_admission(&planned), Ok(None));
    let img_items = admission::input(&planned.request)
        .iter()
        .filter(|item| matches!(item, CodexInputItem::ImageToolOutput { .. }))
        .count();
    assert_eq!(img_items, 6);

    // Push past 16 MiB image budget (25 * ~693 KB > 16 MiB) while text stays small.
    commit_view_image_step(&fixture, 4, 19, "shot-over", &artifact).await?;
    let (mut over_plan, _) = image_plan(&fixture, 200_000, &admission::DiagnosisSlot::default())?;
    assert_structural_refusal(&mut over_plan)
}

fn deterministic_server_compactor(
    fixture: &Fixture,
    input: MessageId,
    prompt: &str,
    step: StepNumber,
    step_plan: crate::production::ProductPlan,
    targets: Arc<dyn crate::target_authority::ProductTargetAuthority>,
    slot: &admission::DiagnosisSlot,
) -> Result<
    (
        grapt_runtime::ProviderAttemptSource<crate::production::ProductPlan>,
        ProductCompactor,
    ),
    String,
> {
    use grapt_runtime::AttemptSource as _;
    let issued = targets.issue().map_err(|e| e.to_string())?;
    let target =
        grapt_provider::CompactionTarget::of(&issued, grapt_provider::ProtocolFamily::ChatGptCodex);
    let state = grapt_provider::compaction_fixture_state(
        &serde_json::json!({"type":"compaction","id":"cmp_cut","encrypted_content":"COMPACTED_M5"}),
        &target,
    );
    let block = grapt_provider::BlockOrdinal::new(0);
    let opener = grapt_provider::AttemptOpener::deterministic(
        [grapt_provider::deterministic::ScriptBuilder::new()
            .raw(AttemptFragment::ReasoningOpened {
                block,
                state: AdapterState::none(),
            })
            .raw(AttemptFragment::ReasoningClosed {
                block,
                state: AdapterState::retain(state).map_err(|e| e.to_string())?,
            })
            .finish(FinishReason::Stop, None)],
        grapt_types::ModelRouteId::new("route_product").ok_or("route")?,
        grapt_provider::OpenerCredential::inject(
            grapt_types::AccountId::new("acct_product").ok_or("account")?,
            grapt_types::CredentialVersion::new("v1").ok_or("version")?,
            grapt_provider::CredentialPlacement::BearerAuthorization,
            grapt_types::Secret::new("SYNTHETIC_SERVER_CUT".into()),
        )
        .map_err(|e| e.to_string())?,
    );
    let aggregate = grapt_store::AggregateId::Session(fixture.session.clone());
    let writer = fixture.on_writer(move |inbox| {
        inbox
            .store()
            .fencing_token(&aggregate)
            .map_err(|e| e.to_string())
    })??;
    let ids = Arc::new(CountingIds(AtomicU64::new(9_000_000)));
    let mut source = grapt_runtime::ProviderAttemptSource::new(
        Arc::new(opener),
        fixture.inbox()?.clone(),
        ids.clone(),
        Arc::new(crate::production_backing::RuntimeClock(Arc::new(
            grapt_store::SystemClock,
        ))),
        fixture.session.clone(),
        grapt_store::AttemptRecordCeiling::new(std::num::NonZeroU32::new(4096).ok_or("ceil")?),
        step_plan,
    );
    source.begin_step(grapt_runtime::StepTerminalHandoff::new(
        step,
        "evt_server_cut_step7"
            .parse::<EventId>()
            .map_err(|e| e.to_string())?,
        1_788_220_800_000,
        writer,
    ));
    let continuation = fixture.continuation(input)?.with_coverage(slot.clone());
    continuation.select_target_with_effort(
        &issued,
        grapt_provider::ProtocolFamily::ChatGptCodex,
        grapt_provider::EffortPolicy::default(),
        None,
    );
    let hub_id = grapt_api::wire::WireId::<EventId>::parse("evt_server_cut_hub".to_owned())
        .ok_or("hub id")?;
    let hub = Arc::new(
        grapt_api::wire::DogfoodEventHub::try_new(
            grapt_api::wire::SseLimits::production().map_err(|e| e.to_string())?,
            grapt_api::wire::ServerConnectedEvent::new(hub_id),
        )
        .map_err(|e| e.to_string())?,
    );
    let feedback = crate::session_status::RetryFeedback::new(
        Arc::new(crate::session_status::LiveActiveExecutions::default()),
        fixture.session.clone(),
        grapt_types::ExecutionId::new("exe_server_cut").ok_or("exec")?,
        grapt_types::ProviderId::new("openai").ok_or("provider")?,
    );
    let compactor = ProductCompactor::new(
        continuation,
        prompt.to_owned(),
        source.compaction_call(),
        targets,
        CompactionAuthorities {
            feedback,
            ids,
            clock: Arc::new(FixedClock),
            hub,
        },
        slot.clone(),
    )
    .with_server_side(true);
    Ok((source, compactor))
}

/// Native server compaction on a reused request covering M5 (2 images) when M6
/// pushes total images past the structural bound commits `from == M6_open`
/// (not `M5_open`), and Step 7 re-plans and admits cleanly without `CompactionDidNotFit`.
#[tokio::test]
async fn server_compaction_cuts_at_assistant_opening_and_replans_cleanly() -> Result<(), String> {
    use grapt_runtime::AttemptSource as _;
    let fixture = Fixture::new("fix-server-cut")?;
    fixture.on_writer(|inbox| {
        grapt_session::instruction::InstructionService::ensure_tables(inbox.store_mut())
            .map_err(|e| e.to_string())
    })??;
    fixture.record_exchange().await?;
    let receipt = screenshot_receipt(520_000)?;
    let artifact = capture_secret_mcp_artifact(fixture.artifacts()?, receipt.as_bytes())?;
    commit_view_image_step(&fixture, 2, 12, "m4", &artifact).await?;
    let m5_open = commit_view_image_step(&fixture, 3, 2, "m5", &artifact).await?;

    let slot = admission::DiagnosisSlot::default();
    let (mut step6_plan, targets) = image_plan(&fixture, 200_000, &slot)?;
    let planned6 = step6_plan
        .plan(
            StepNumber::new(6).ok_or("step")?,
            1,
            grapt_runtime::HistoryGeneration::new(1),
        )
        .map_err(|r| format!("step 6 refused: {}", r.detail))?;
    assert_eq!(step6_plan.context_admission(&planned6), Ok(None));
    slot.sent();

    let m6_open = commit_view_image_step(&fixture, 4, 12, "m6", &artifact).await?;
    assert!(m6_open > m5_open);

    let step7 = StepNumber::new(7).ok_or("step")?;
    let (mut source, mut compactor) = deterministic_server_compactor(
        &fixture,
        fixture.input.clone(),
        "use the tool",
        step7,
        step6_plan,
        targets,
        &slot,
    )?;
    let _prepared_refusal = source
        .prepare_context(step7, 1, grapt_runtime::HistoryGeneration::new(1))
        .await;
    assert_eq!(
        slot.matching(grapt_types::CompactionTrigger::StructuralBound)
            .map(|d| d.trigger),
        Some(grapt_types::CompactionTrigger::StructuralBound)
    );
    let (_, cancel_rx) = tokio::sync::watch::channel(None);
    let residency = grapt_runtime::DrainResidency::new();
    let cancellation = grapt_runtime::Cancellation::new(cancel_rx, residency.token());
    let result = compactor
        .compact(grapt_runtime::CompactionContext {
            step: step7,
            preceding_ordinal: 0,
            generation: grapt_runtime::HistoryGeneration::new(1),
            cancellation,
            trigger: grapt_types::CompactionTrigger::StructuralBound,
            max_attempts: 5,
        })
        .await
        .map_err(|by| format!("interrupted: {by:?}"))?;
    result.map_err(|e| format!("server compaction failed: {e}"))?;

    let (session, input, artifacts) = (
        fixture.session.clone(),
        fixture.input.clone(),
        Arc::clone(fixture.artifacts()?),
    );
    let retained = fixture.on_writer(move |inbox| {
        super::super::retained::RetainedContext::load(inbox, &artifacts, &session, &input)
            .map_err(|e| e.to_string())
    })??;
    let retained = retained.ok_or("no committed compaction descriptor")?;
    assert_eq!(
        retained.from.value(),
        m6_open,
        "server compaction must cut at M6_open ({m6_open}), not rewind to M5_open ({m5_open})"
    );

    let (mut replan, _) = image_plan(&fixture, 200_000, &slot)?;
    let planned7 = replan
        .plan(step7, 1, grapt_runtime::HistoryGeneration::new(2))
        .map_err(|r| {
            format!(
                "step 7 re-plan failed after server compaction: {}",
                r.detail
            )
        })?;
    assert_eq!(replan.context_admission(&planned7), Ok(None));
    Ok(())
}

/// Six high-detail screenshots returned by local `read` admit cleanly under the
/// 16 MiB image budget, while 6 x 1 MiB plain-text local `read` outputs still
/// trigger `StructuralBound` at 4 MiB, and >128 tiny images trigger
/// `StructuralBound` via `MAX_REQUEST_IMAGES`.
#[tokio::test]
async fn multimodal_read_screenshots_admit_while_plaintext_reads_and_image_count_refuse(
) -> Result<(), String> {
    let img_fx = Fixture::new("fix-read-imgs")?;
    img_fx.record_exchange().await?;
    let receipt = screenshot_receipt(520_000)?;
    let img_art = capture_secret_mcp_artifact(img_fx.artifacts()?, receipt.as_bytes())?;
    commit_local_tool_step(&img_fx, 2, 3, "read", "rimg", &img_art).await?;
    commit_local_tool_step(&img_fx, 3, 3, "read", "rimg", &img_art).await?;
    let (mut img_plan, _) = image_plan(&img_fx, 200_000, &admission::DiagnosisSlot::default())?;
    let planned = img_plan
        .plan(
            StepNumber::new(4).ok_or("step")?,
            1,
            grapt_runtime::HistoryGeneration::new(1),
        )
        .map_err(|r| format!("6 read screenshots refused: {}", r.detail))?;
    assert_eq!(img_plan.context_admission(&planned), Ok(None));
    let count = admission::input(&planned.request)
        .iter()
        .filter(|item| matches!(item, CodexInputItem::ImageToolOutput { .. }))
        .count();
    assert_eq!(count, 6);

    let text_fx = Fixture::new("fix-read-text")?;
    text_fx.record_exchange().await?;
    let plain = format!("1| {}\n", "a".repeat(1_000_000));
    let text_art = capture_secret_mcp_artifact(text_fx.artifacts()?, plain.as_bytes())?;
    commit_local_tool_step(&text_fx, 2, 6, "read", "rtxt", &text_art).await?;
    let (mut text_plan, _) = image_plan(&text_fx, 200_000, &admission::DiagnosisSlot::default())?;
    assert_structural_refusal(&mut text_plan)?;

    let cnt_fx = Fixture::new("fix-img-cnt")?;
    cnt_fx.record_exchange().await?;
    let tiny = screenshot_receipt(16)?;
    let tiny_art = capture_secret_mcp_artifact(cnt_fx.artifacts()?, tiny.as_bytes())?;
    commit_view_image_step(&cnt_fx, 2, 129, "tiny", &tiny_art).await?;
    let (mut cnt_plan, _) = image_plan(&cnt_fx, 200_000, &admission::DiagnosisSlot::default())?;
    assert_structural_refusal(&mut cnt_plan)
}

fn dummy_tail_preparation(
    session: &SessionId,
    input: &MessageId,
    from: u64,
    source_head: u64,
    prefix_items: usize,
) -> Result<super::super::summarization::SummaryPreparation, String> {
    let prefix = (0..prefix_items)
        .map(|_| {
            CodexInputItem::Message(grapt_provider::InputMessage {
                role: grapt_provider::MessageRole::User,
                content: "p".to_owned(),
            })
        })
        .collect();
    Ok(super::super::summarization::SummaryPreparation {
        text: String::new(),
        selection: super::super::retained::Selection {
            session: session.clone(),
            input: input.clone(),
            compaction: grapt_types::CompactionId::new("cmp_chk").ok_or("cmp")?,
            from,
            source_head,
            preserved_prefix_until: None,
            admission: None,
            server: None,
            summary_plan: None,
        },
        preserved_prefix: Vec::new(),
        preserved_plan: Default::default(),
        prefix,
        tool_ledger_index: None,
        retained: Vec::new(),
        protected_minimum: Vec::new(),
        protected_minimum_seed: Default::default(),
        recent: Vec::new(),
        previous_generation: None,
        source_epoch: grapt_types::ContextEpoch::FIRST,
        removed_bytes: 0,
        base_removed_bytes: 0,
        retained_bytes: 0,
        quote: None,
        replaced: Vec::new(),
    })
}

/// `rebuilt_tail_exceeds_structural_bound` counts a preceding current input's
/// `userImages` and text as well as overhead item count alongside the tail.
#[tokio::test]
async fn rebuilt_tail_check_counts_current_user_images_and_overhead_items() -> Result<(), String> {
    let fixture = Fixture::new("fix-tail-cur-img")?;
    let receipt = screenshot_receipt(520_000)?;
    let artifact = capture_secret_mcp_artifact(fixture.artifacts()?, receipt.as_bytes())?;
    let img_refs = vec![artifact.reference().clone(); 4];
    let current_id: MessageId = "msg_cur_imgs"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let (session, input) = (fixture.session.clone(), current_id.clone());
    fixture.on_writer(move |inbox| -> Result<(), String> {
        let admitted: EventId = "evt_admit_cur_imgs"
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        let promoted: EventId = "evt_promote_cur_imgs"
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        inbox
            .admit_with_images(
                grapt_session::inbox::AdmitRequest {
                    event_id: &admitted,
                    session: &session,
                    input: &input,
                    text: "inspect screenshots",
                    delivery: grapt_types::DeliveryMode::Queue,
                    resume: true,
                    created_ms: 1234,
                },
                &img_refs,
            )
            .map_err(|e| e.to_string())?;
        inbox
            .promote_next(
                &session,
                grapt_session::inbox::PromoteScope::InputAtIdle,
                &mut || promoted.clone(),
                1234,
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    })??;
    let m2_open = commit_view_image_step(&fixture, 2, 21, "tail-over", &artifact).await?;
    let m3_open = commit_view_image_step(&fixture, 3, 1, "tail-ok", &artifact).await?;

    let slot = admission::DiagnosisSlot::default();
    let (step_plan, targets) = image_plan(&fixture, 200_000, &slot)?;
    let step = StepNumber::new(4).ok_or("step")?;
    let (_source, compactor) = deterministic_server_compactor(
        &fixture,
        current_id.clone(),
        "inspect screenshots",
        step,
        step_plan,
        targets,
        &slot,
    )?;
    // Tail at m2_open has 22 images (~15.2 MiB <= 16 MiB alone), plus 4 userImages (~2.77 MiB) = ~18 MiB > 16 MiB.
    assert!(compactor
        .rebuilt_tail_exceeds_structural_bound(
            &dummy_tail_preparation(&fixture.session, &current_id, m2_open, m3_open, 0)?,
            &[],
            None,
        )
        .map_err(|e| e.to_string())?);
    // Tail at m3_open has 1 image (~0.69 MiB) + 4 userImages (~2.77 MiB) = ~3.46 MiB <= 16 MiB.
    assert!(!compactor
        .rebuilt_tail_exceeds_structural_bound(
            &dummy_tail_preparation(&fixture.session, &current_id, m3_open, m3_open, 0)?,
            &[],
            None,
        )
        .map_err(|e| e.to_string())?);
    // Overhead item count plus tail exceeding MAX_CONTEXT_ITEMS must also reject.
    assert!(compactor
        .rebuilt_tail_exceeds_structural_bound(
            &dummy_tail_preparation(
                &fixture.session,
                &current_id,
                m3_open,
                m3_open,
                MAX_CONTEXT_ITEMS,
            )?,
            &[],
            None,
        )
        .map_err(|e| e.to_string())?);
    Ok(())
}
