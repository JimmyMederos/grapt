use grapt_provider::{CodexInputItem, CodexToolText, InputMessage, MessageRole, ToolName};
use grapt_session::history::{AssistantMessage, CommittedPosition, HistoryRow, MessageHistory};
use grapt_store::event::{
    session_message::{
        self, AssistantMessageOpenedFact, ContentAppendedFact, ContentBlockKind,
        ContentBlockOpenedFact,
    },
    session_step_ended::{self, StepEndedFact},
};
use grapt_types::{
    ArtifactDigest, ArtifactId, ArtifactRef, CaptureDisposition, ContentKind, ContentOrdinal,
    EventId, MessageId, NormalizedContentItem, PhysicalAttemptId, ProviderCompletionDisposition,
    StepNumber, ToolCallId,
};

use super::*;

fn msg(role: MessageRole, content: &str) -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role,
        content: content.to_owned(),
    })
}

fn call(id: &str) -> Result<CodexInputItem, String> {
    Ok(CodexInputItem::ToolCall {
        call: ToolCallId::new(id).ok_or("call")?,
        tool: ToolName::new("read").ok_or("tool")?,
        arguments: CodexToolText::try_new("{\"path\":\"a.rs\"}".into())
            .map_err(|e| e.to_string())?,
    })
}

fn output(id: &str, text: &str) -> Result<CodexInputItem, String> {
    Ok(CodexInputItem::ToolOutput {
        call: ToolCallId::new(id).ok_or("call")?,
        output: CodexToolText::try_new(text.into()).map_err(|e| e.to_string())?,
        is_error: false,
    })
}

fn fold_assistant(
    id: &str,
    opened_seq: u64,
    content_seq: u64,
    terminal_seq: Option<u64>,
) -> Result<AssistantMessage, String> {
    let mut fold = MessageHistory::default();
    let attempt = PhysicalAttemptId::new(format!("att_{id}")).ok_or("attempt")?;
    let message: MessageId = id
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    let opened = session_message::encode_opened(&AssistantMessageOpenedFact::new(
        attempt.clone(),
        StepNumber::new(1).ok_or("step")?,
        message.clone(),
    ));
    fold.apply(HistoryRow {
        seq: opened_seq,
        kind_name: "session.assistant-message.opened",
        kind_version: 1,
        data: &opened,
    })
    .map_err(|e| e.to_string())?;
    let block = session_message::encode_block_opened(&ContentBlockOpenedFact::new(
        attempt,
        message.clone(),
        0,
        ContentBlockKind::Text,
    ));
    fold.apply(HistoryRow {
        seq: opened_seq,
        kind_name: "session.content-block.opened",
        kind_version: 1,
        data: &block,
    })
    .map_err(|e| e.to_string())?;
    let artifact = ArtifactRef::new(
        ArtifactId::new(format!("art_{content_seq}")).ok_or("art")?,
        4,
        ArtifactDigest::new("0".repeat(64)).ok_or("digest")?,
    );
    let appended = session_message::encode_appended(
        &ContentAppendedFact::new(
            message,
            NormalizedContentItem::new(ContentOrdinal::new(0), ContentKind::Text, artifact),
            CaptureDisposition::Complete,
        )
        .map_err(|e| e.to_string())?,
    );
    fold.apply(HistoryRow {
        seq: content_seq,
        kind_name: "session.content.appended",
        kind_version: 1,
        data: &appended,
    })
    .map_err(|e| e.to_string())?;
    if let Some(term_seq) = terminal_seq {
        let ended = session_step_ended::encode(&StepEndedFact::new(
            StepNumber::new(1).ok_or("step")?,
            ProviderCompletionDisposition::AssertedComplete,
        ));
        fold.apply(HistoryRow {
            seq: term_seq,
            kind_name: "session.step.ended",
            kind_version: 2,
            data: &ended,
        })
        .map_err(|e| e.to_string())?;
    }
    let mut msg = fold
        .messages()
        .map_err(|e| e.to_string())?
        .into_iter()
        .next()
        .ok_or_else(|| "missing message".to_owned())?;
    if let Some(term_seq) = terminal_seq {
        let event: EventId = format!("evt_end_{id}")
            .parse()
            .map_err(|e: grapt_types::IdError| e.to_string())?;
        msg.terminal_committed = Some(CommittedPosition {
            event,
            seq: term_seq,
            created_ms: 0,
        });
    }
    Ok(msg)
}

#[test]
fn annotations_use_prefix_budget_without_reducing_compacted_history(
) -> Result<(), Box<dyn std::error::Error>> {
    let rows = [
        (Some(1), msg(MessageRole::User, "task")),
        (Some(1), msg(MessageRole::System, &"a".repeat(3000))),
        (Some(1), msg(MessageRole::User, "hook")),
        (Some(3), CodexInputItem::AssistantResponseStart),
        (Some(3), msg(MessageRole::Assistant, "done")),
    ];
    let mut input = PrefixPlanInput {
        positioned: &rows,
        turn_annotations: &std::collections::BTreeSet::from([1, 2]),
        messages: &[fold_assistant("msg_end", 2, 3, Some(4))?],
        compaction_cut: 20,
        total_removable_bytes: 3500,
        governing_objective_seq: 1,
        current_seq: 20,
        prior_prefix_cap: None,
        target: None,
        budget: PrefixBudget::for_window(128_000, None),
    };
    let plan = plan_preserved_prefix(&input)?;
    let candidate = plan.candidates.last().ok_or("lost warm exchange")?;
    assert_eq!(candidate.item_count, rows.len());
    assert!(candidate.bytes >= 3000);
    assert!(candidate.kept_removable_bytes < 3000);
    input.budget.max_bytes = candidate.bytes - 1;
    assert!(plan_preserved_prefix(&input)?.candidates.is_empty());
    Ok(())
}

fn plan_with(
    positioned: &[(Option<u64>, CodexInputItem)],
    messages: &[AssistantMessage],
    prior_prefix_cap: Option<u64>,
    max_units: usize,
) -> Result<PreservedPrefixPlan, String> {
    plan_preserved_prefix(&PrefixPlanInput {
        positioned,
        turn_annotations: &Default::default(),
        messages,
        compaction_cut: 20,
        total_removable_bytes: 3_500,
        governing_objective_seq: 1,
        current_seq: 20,
        prior_prefix_cap,
        target: None,
        budget: PrefixBudget {
            max_units,
            max_bytes: MAX_PRESERVED_PREFIX_BYTES,
            max_image_bytes: MAX_PRESERVED_PREFIX_IMAGE_BYTES,
            max_reasoning_bytes: MAX_PRESERVED_REASONING_BYTES,
            max_items: MAX_PRESERVED_PREFIX_ITEMS,
            min_compacted_bytes: MIN_COMPACTED_MIDDLE_BYTES,
        },
    })
    .map_err(|e| e.to_string())
}

#[test]
fn planner_selects_longest_clean_exchange_excludes_dangling_and_respects_tight_budget(
) -> Result<(), String> {
    let positioned = vec![
        (Some(1), msg(MessageRole::User, "Governing objective")),
        (Some(3), CodexInputItem::AssistantResponseStart),
        (Some(3), call("call_1")?),
        (Some(5), output("call_1", "small result")?),
        (Some(7), CodexInputItem::AssistantResponseStart),
        (Some(7), msg(MessageRole::Assistant, "Turn 1 done.")),
        (Some(10), msg(MessageRole::User, "Follow-up turn 2")),
        (Some(12), CodexInputItem::AssistantResponseStart),
        (Some(12), call("call_2")?),
        (Some(14), output("call_2", &"x".repeat(2_000))?),
    ];
    let messages = vec![
        fold_assistant("msg_a1", 2, 3, Some(4))?,
        fold_assistant("msg_a2", 6, 7, Some(8))?,
        fold_assistant("msg_a3", 11, 12, Some(13))?,
    ];
    let plan = plan_with(&positioned, &messages, None, 1_000)?;
    let asst_end = plan
        .candidates
        .iter()
        .find(|c| c.item_count == 6)
        .ok_or("expected Turn 1 assistant-end candidate")?;
    assert_eq!(
        asst_end.until, 9,
        "must advance cleanly past StepEnded seq 8"
    );
    assert_eq!(asst_end.summary.tail_role, PrefixTailRole::Assistant);
    let best = plan
        .candidates
        .last()
        .ok_or("expected Turn 2 user candidate")?;
    assert_eq!(best.until, 11);
    assert_eq!(best.item_count, 7);
    assert_eq!(best.summary.tail_role, PrefixTailRole::User);
    assert!(!validate_preserved_prefix_join(
        grapt_provider::ProtocolFamily::AnthropicMessages,
        &best.summary,
        MessageRole::User,
    ));
    assert!(validate_preserved_prefix_join(
        grapt_provider::ProtocolFamily::AnthropicMessages,
        &asst_end.summary,
        MessageRole::User,
    ));

    let unclosed = vec![
        fold_assistant("msg_a1", 2, 3, Some(4))?,
        fold_assistant("msg_a2", 6, 7, None)?,
    ];
    let safe = plan_with(&positioned, &unclosed, None, 1_000)?;
    assert_eq!(safe.candidates.last().map(|c| c.until), Some(6));

    let tight = plan_with(&positioned, &messages, None, 50)?;
    assert!(tight.candidates.is_empty());

    let chained_none = plan_with(&positioned, &messages, Some(0), 1_000)?;
    assert!(chained_none.candidates.is_empty());
    Ok(())
}
