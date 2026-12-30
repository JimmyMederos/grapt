//! Responses reasoning replay in the continuation: kept in place before its
//! call, bounded per request, and dropped once a summary covers it.
use super::*;
use crate::continuation::rows::MAX_REASONING_REPLAY_BYTES;
use grapt_provider::BlockOrdinal;
use grapt_store::event::session_message::AssistantSelection;

/// One Step whose reasoning items precede a failed `read` call.
async fn reasoning_exchange(fixture: &Fixture, items: &[String]) -> Result<(), String> {
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &fixture.input,
        "use the tool",
    )?;
    let selection = AssistantSelection::new(
        AgentId::new("rr-agent").ok_or("agent")?,
        grapt_types::ProviderId::new("openai").ok_or("provider")?,
        grapt_types::ModelId::new("rr-model").ok_or("model")?,
        None,
    );
    let mut owner = fixture
        .elect(1, CountingIds::default())
        .await?
        .with_selection(selection)
        .map_err(|error| error.to_string())?;
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: PhysicalAttemptId::new("pat_rr").ok_or("attempt")?,
        })
        .await
        .map_err(|error| error.to_string())?;
    let call = ToolCallId::new("call_rr").ok_or("call")?;
    let mut fragments = reasoning_fragments(items)?;
    fragments.push(AttemptFragment::ToolCalled {
        call: call.clone(),
        tool: READ_TOOL.into(),
        input: r#"{"path":"fixture.txt"}"#.into(),
        execution: ToolExecution::Local,
        state: AdapterState::none(),
    });
    for fragment in fragments {
        owner
            .commit(DurableFact::Fragment {
                fragment: Box::new(fragment),
            })
            .await
            .map_err(|error| error.to_string())?;
    }
    owner
        .commit(DurableFact::ToolTerminal {
            call,
            outcome: ToolTerminalOutcome::Failed {
                reason: grapt_types::ToolFailureReason::EffectFailed,
                detail: None,
            },
        })
        .await
        .map_err(|error| error.to_string())?;
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn reasoning_fragments(items: &[String]) -> Result<Vec<AttemptFragment>, String> {
    let mut fragments = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let block = BlockOrdinal::new(u32::try_from(index).map_err(|error| error.to_string())?);
        fragments.extend([
            AttemptFragment::ReasoningOpened {
                block,
                state: AdapterState::none(),
            },
            AttemptFragment::ReasoningClosed {
                block,
                state: AdapterState::retain(item.as_str()).map_err(|error| error.to_string())?,
            },
        ]);
    }
    Ok(fragments)
}

/// A whole turn that reasons `items` and answers, then the next prompt.
async fn reasoning_turn(
    fixture: &Fixture,
    turn: u32,
    items: &[String],
) -> Result<MessageId, String> {
    let selection = AssistantSelection::new(
        AgentId::new("rr-agent").ok_or("agent")?,
        grapt_types::ProviderId::new("openai").ok_or("provider")?,
        grapt_types::ModelId::new("rr-model").ok_or("model")?,
        None,
    );
    let ids = CountingIds(AtomicU64::new(u64::from(turn) * 1_000));
    let mut owner = (fixture.elect(turn, ids).await?)
        .with_selection(selection)
        .map_err(|error| error.to_string())?;
    let block = BlockOrdinal::new(u32::try_from(items.len()).map_err(|error| error.to_string())?);
    let state = AdapterState::none;
    let mut facts = vec![DurableFact::AttemptStarted {
        attempt: PhysicalAttemptId::new(format!("pat_rr_{turn}")).ok_or("attempt")?,
    }];
    let answer = [
        AttemptFragment::TextOpened {
            block,
            state: state(),
        },
        AttemptFragment::TextDelta {
            block,
            text: format!("answer {turn}. ").repeat(400),
            state: state(),
        },
        AttemptFragment::TextClosed {
            block,
            state: state(),
        },
    ];
    facts.extend(
        (reasoning_fragments(items)?.into_iter().chain(answer))
            .map(|fragment| DurableFact::Fragment {
                fragment: Box::new(fragment),
            })
            .chain([DurableFact::StepEnded {
                finish: FinishReason::Stop,
            }]),
    );
    for fact in facts {
        owner
            .commit(fact)
            .await
            .map_err(|error| error.to_string())?;
    }
    drop(owner);
    let next = format!("msg_rr_{turn}");
    super::warm_prefix::promote_with_delivery(fixture, &next, "NEXT", DeliveryMode::Queue)
}

/// Turn `turn`'s two 60 KiB reasoning items.
fn turn_items(turn: u32) -> [String; 2] {
    ["a", "b"].map(|part| item(&format!("rs_rr_{turn}_{part}"), 60 * 1024))
}

fn planned(
    continuation: &DurableContinuation,
) -> Result<crate::continuation::request_context::RequestContext, String> {
    continuation
        .request_context("NEXT", false, None, true)
        .map_err(|error| error.to_string())
}

/// Commit a text compaction in a window large enough that only the
/// reasoning bound limits the prefix it preserves.
fn compact(fixture: &Fixture, continuation: &DurableContinuation, id: &str) -> Result<(), String> {
    let compaction = grapt_types::CompactionId::new(id).ok_or("compaction")?;
    let selected = continuation.prepare_summary("NEXT", &compaction, 8_000_000)?;
    assert!(selected.selection.preserved_prefix_until.is_some());
    let policy = crate::continuation::retained::RETENTION_POLICY;
    summary_tests::commit_selection_with_policy(fixture, &selected, compaction, policy)
}

fn reasoning_bytes(context: &crate::continuation::request_context::RequestContext) -> usize {
    let rows = context.preserved.rows.iter().chain(&context.rows);
    let items: Vec<_> = rows.map(|(_, item)| item.clone()).collect();
    reasoning(&items).iter().map(|item| item.byte_len()).sum()
}

fn item(id: &str, encrypted: usize) -> String {
    serde_json::json!({
        "kind": "openai-reasoning-v1",
        "item": {"type": "reasoning", "id": id, "summary": [], "encrypted_content": "e".repeat(encrypted)},
        "binding": vec![0u8; 32],
    })
    .to_string()
}

fn reasoning(input: &[CodexInputItem]) -> Vec<&grapt_provider::ProviderReplay> {
    input
        .iter()
        .filter_map(|item| match item {
            CodexInputItem::ProviderReplay(replay) if replay.is_responses_reasoning() => {
                Some(replay)
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn rr_reasoning_replays_in_place_before_its_call() -> Result<(), String> {
    let fixture = Fixture::new("rr-in-place")?;
    reasoning_exchange(&fixture, &[item("rs_rr_0", 16)]).await?;
    let input = fixture
        .continuation(fixture.input.clone())?
        .request_input("use the tool", true)?;
    assert!(
        matches!(
            &input[..],
            [
                CodexInputItem::Message(_),
                CodexInputItem::AssistantResponseStart,
                CodexInputItem::ProviderReplay(replay),
                CodexInputItem::ToolCall { .. },
                CodexInputItem::ToolOutput { is_error: true, .. }
            ] if replay.is_responses_reasoning()
        ),
        "{input:?}"
    );
    Ok(())
}

#[tokio::test]
async fn rr_reasoning_past_the_request_bound_is_not_replayed_and_the_oldest_stays(
) -> Result<(), String> {
    let fixture = Fixture::new("rr-bound")?;
    // 60 KiB items: 34 fit the 2 MiB bound, the 35th does not.
    let each = 60 * 1024;
    let fit = MAX_REASONING_REPLAY_BYTES / (each + "rs_rr_00".len());
    let items: Vec<String> = (0..=fit)
        .map(|index| item(&format!("rs_rr_{index:02}"), each))
        .collect();
    reasoning_exchange(&fixture, &items).await?;
    let input = fixture
        .continuation(fixture.input.clone())?
        .request_input("use the tool", true)?;
    let kept = reasoning(&input);
    assert_eq!(kept.len(), fit, "the item past the bound is dropped");
    assert!(
        kept.iter().map(|replay| replay.byte_len()).sum::<usize>() <= MAX_REASONING_REPLAY_BYTES
    );
    assert!(
        matches!(input.last(), Some(CodexInputItem::ToolOutput { .. })),
        "the turn's call and result remain"
    );
    // The drop is reported, by count and size, for admission to act on.
    let reported = fixture
        .continuation(fixture.input.clone())?
        .request_context("use the tool", true, None, true)
        .map_err(|error| error.to_string())?
        .reasoning_omitted
        .ok_or("the drop was silent")?;
    assert_eq!(reported.items, 1);
    assert!((each..each + 1024).contains(&reported.bytes));
    Ok(())
}

#[tokio::test]
async fn rr_reasoning_a_summary_covers_is_not_replayed() -> Result<(), String> {
    let fixture = Fixture::new("rr-summary")?;
    reasoning_exchange(&fixture, &[item("rs_rr_0", 16)]).await?;
    let continuation = fixture.continuation(fixture.input.clone())?;
    assert_eq!(
        reasoning(&continuation.request_input("use the tool", true)?).len(),
        1
    );
    let compaction = grapt_types::CompactionId::new("rr-summary").ok_or("compaction")?;
    let mut selected = continuation.prepare_summary("use the tool", &compaction, 128_000)?;
    // Retain the whole exchange verbatim beside the summary, as a working
    // tail does, so only the reasoning rule decides what is dropped.
    selected.selection.from = 0;
    summary_tests::commit_selection(&fixture, &selected, compaction)?;
    let after = continuation.request_input("use the tool", true)?;
    assert!(
        after
            .iter()
            .any(|item| matches!(item, CodexInputItem::ToolCall { .. })),
        "the summary retains the exchange, so only the reasoning is dropped: {after:?}"
    );
    assert!(reasoning(&after).is_empty(), "{after:?}");
    Ok(())
}

/// A text compaction of a session whose reasoning is at its bound keeps a warm
/// prefix, and still frees at least half the allowance: the reasoning of many
/// more turns is replayed before any is left out again.
#[tokio::test]
async fn rr_a_text_compaction_leaves_room_for_the_next_turns_reasoning() -> Result<(), String> {
    let fixture = Fixture::new("rr-churn")?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &fixture.input,
        "objective",
    )?;
    let mut compacted = Vec::new();
    for turn in 1..=36 {
        let input = reasoning_turn(&fixture, turn, &turn_items(turn)).await?;
        let continuation = fixture.continuation(input)?;
        if planned(&continuation)?.reasoning_omitted.is_none() {
            continue;
        }
        compact(&fixture, &continuation, &format!("rr-churn-{turn}"))?;
        let after = planned(&continuation)?;
        assert_eq!(after.reasoning_omitted, None);
        let kept = reasoning_bytes(&after);
        assert!(kept <= MAX_REASONING_REPLAY_BYTES / 2, "{turn}: {kept}");
        compacted.push(turn);
    }
    assert!(compacted.len() >= 2, "{compacted:?}");
    assert!(
        compacted.windows(2).all(|pair| pair[1] - pair[0] >= 8),
        "compactions churn: {compacted:?}"
    );
    Ok(())
}

/// Responses reasoning counts toward the replay bound only for a target that
/// can carry it. Any other protocol, or another model, neither carries nor
/// misses it. Back on the first target, what a prefix preserved meanwhile
/// cannot carry is reported along with the rest.
#[tokio::test]
async fn rr_only_a_target_that_replays_reasoning_is_charged_or_misses_it() -> Result<(), String> {
    use grapt_provider::ProtocolFamily as Family;
    let fixture = Fixture::new("rr-switch")?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &fixture.input,
        "objective",
    )?;
    let mut input = fixture.input.clone();
    for turn in 1..=20 {
        input = reasoning_turn(&fixture, turn, &turn_items(turn)).await?;
    }
    let continuation = fixture.continuation(input)?;
    let target = |family, model: &str| super::warm_prefix::target_for(family, model);
    let on = |target| {
        *super::lock(&continuation.redeemer) = Some(target);
        planned(&continuation)
    };
    for family in [Family::OpenAiResponses, Family::ChatGptCodex] {
        let context = on(target(family, "rr-model")?)?;
        assert!(context.reasoning_omitted.is_some(), "{family:?}");
        assert!(reasoning_bytes(&context) > MAX_REASONING_REPLAY_BYTES / 2);
    }
    for (family, model) in [
        (Family::AnthropicMessages, "rr-model"),
        (Family::GoogleGemini, "rr-model"),
        (Family::BedrockConverse, "rr-model"),
        (Family::OpenAiCompatible, "rr-model"),
        (Family::OpenAiResponses, "another-model"),
    ] {
        let context = on(target(family, model)?)?;
        assert_eq!(context.reasoning_omitted, None, "{family:?} {model}");
        assert_eq!(reasoning_bytes(&context), 0, "{family:?} {model}");
    }
    // Compacted while no target carried the reasoning, so nothing capped it.
    compact(&fixture, &continuation, "rr-switched")?;
    let context = on(target(Family::OpenAiResponses, "rr-model")?)?;
    assert!(context.preserved.until.is_some());
    let prefix = context.preserved.reasoning_omitted;
    assert!(prefix.is_some_and(|omitted| omitted.items > 0));
    assert_eq!(context.reasoning_omitted, prefix);
    Ok(())
}

/// Reasoning is bound to the protocol, endpoint and account that produced it.
/// After a switch between them on one model, more than the whole allowance of
/// the old reasoning neither takes room from the new nor counts as missing.
#[tokio::test]
async fn rr_reasoning_of_another_binding_leaves_the_allowance_to_the_newest() -> Result<(), String>
{
    use grapt_provider::ProtocolFamily::{ChatGptCodex, OpenAiResponses};
    let target = |family, account: &str, base: &str| {
        let endpoint = grapt_provider::EndpointConfig::new()
            .with_attempt_override(base)
            .resolve(family)
            .map_err(|error| error.to_string())?
            .bind(
                family,
                grapt_types::ModelRouteId::new("route").ok_or("route")?,
            );
        super::warm_prefix::target_on(family, "rr-model", account)
            .map(|target| target.with_endpoint(Some(endpoint)))
    };
    const BASE: &str = "https://one.example/v1";
    let bound = |turn, target: &grapt_provider::CompactionTarget| {
        let binding = target.reasoning_binding().ok_or("binding")?;
        let mut items = turn_items(turn);
        for item in &mut items {
            let mut state: serde_json::Value =
                serde_json::from_str(item).map_err(|error| error.to_string())?;
            state["binding"] = serde_json::json!(binding);
            *item = state.to_string();
        }
        Ok::<_, String>(items)
    };
    let fixture = Fixture::new("rr-binding")?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &fixture.input,
        "objective",
    )?;
    let first = target(OpenAiResponses, "acc", BASE)?;
    for turn in 1..=18 {
        reasoning_turn(&fixture, turn, &bound(turn, &first)?).await?;
    }
    for (turn, switched) in [
        (19, target(OpenAiResponses, "another", BASE)?),
        (20, target(ChatGptCodex, "acc", BASE)?),
        (
            21,
            target(OpenAiResponses, "acc", "https://two.example/v1")?,
        ),
    ] {
        let items = bound(turn, &switched)?;
        let input = reasoning_turn(&fixture, turn, &items).await?;
        let continuation = fixture.continuation(input)?;
        *super::lock(&continuation.redeemer) = Some(switched);
        let context = planned(&continuation)?;
        assert_eq!(context.reasoning_omitted, None, "{turn}");
        let kept = reasoning_bytes(&context);
        assert!((120 * 1024..125 * 1024).contains(&kept), "{turn}: {kept}");
        // The producer still replays its own up to the bound, and misses the rest.
        *super::lock(&continuation.redeemer) = Some(first.clone());
        assert!(planned(&continuation)?.reasoning_omitted.is_some());
    }
    Ok(())
}
