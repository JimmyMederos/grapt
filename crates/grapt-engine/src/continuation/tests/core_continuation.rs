use super::*;

#[tokio::test]
async fn next_prompt_and_reopen_preserve_prior_user_and_assistant_context() -> Result<(), String> {
    let mut fixture = Fixture::new("conversation-memory")?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &fixture.input,
        "Remember cobalt orchard.",
    )?;
    let mut owner = fixture.elect(1, CountingIds::default()).await?;
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: PhysicalAttemptId::new("pat_context_memory")
                .ok_or("fixture attempt invalid")?,
        })
        .await
        .map_err(|error| error.reason)?;
    for fragment in [
        AttemptFragment::TextOpened {
            block: grapt_provider::BlockOrdinal::new(0),
            state: AdapterState::none(),
        },
        AttemptFragment::TextDelta {
            block: grapt_provider::BlockOrdinal::new(0),
            text: "I will remember cobalt orchard.".to_owned(),
            state: AdapterState::none(),
        },
    ] {
        owner
            .commit(DurableFact::Fragment {
                fragment: Box::new(fragment),
            })
            .await
            .map_err(|error| error.reason)?;
    }
    // Interruption still preserves observed assistant bytes for future input.
    owner
        .commit(DurableFact::StepFailed {
            failure: grapt_runtime::StepFailure::new(
                grapt_types::StepTerminalReason::Interrupted {
                    by: grapt_types::InterruptionSource::User,
                },
                "fixture interrupt",
            ),
        })
        .await
        .map_err(|error| error.reason)?;
    drop(owner);
    let next: MessageId = "msg_context_recall"
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &next,
        "What phrase did I give you?",
    )?;
    let expected = vec![
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: "Remember cobalt orchard.".to_owned(),
        }),
        CodexInputItem::AssistantResponseStart,
        CodexInputItem::Message(InputMessage {
            role: MessageRole::Assistant,
            content: "I will remember cobalt orchard.".to_owned(),
        }),
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: "What phrase did I give you?".to_owned(),
        }),
    ];
    assert_eq!(
        fixture
            .continuation(next.clone())?
            .request_input("What phrase did I give you?", false)?,
        expected
    );
    fixture.close();
    assert_eq!(
        fixture
            .reopen(next)?
            .request_input("What phrase did I give you?", false)?,
        expected
    );
    Ok(())
}

#[tokio::test]
async fn reopened_history_retains_prior_exchange_as_context_for_new_input() -> Result<(), String> {
    let mut fixture = Fixture::new("reopen")?;
    fixture.record_exchange().await?;
    let new_input = "msg_d2a_new_input"
        .parse::<MessageId>()
        .map_err(|error| error.to_string())?;
    promote_test_input(fixture.inbox()?, &fixture.session, &new_input, "new work")?;
    fixture.close();

    let continuation = fixture.reopen(fixture.input.clone())?;
    let new_continuation = fixture.reopen(new_input)?;
    let old_context = continuation.request_input("use the tool", true)?;
    assert_exchange(&old_context)?;
    let mut expected = old_context;
    expected.push(CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content: "new work".to_owned(),
    }));
    assert_eq!(
        new_continuation.request_input("new work", false)?,
        expected,
        "a new prompt lost its prior tool exchange from context"
    );
    let refusal = new_continuation
        .request_input("new work", true)
        .err()
        .ok_or_else(|| "continued Step accepted missing tool evidence".to_owned())?;
    assert_eq!(
        refusal,
        "continued Step has no complete durable tool exchange"
    );
    Ok(())
}

#[tokio::test]
async fn missing_terminal_refuses_continuation() -> Result<(), String> {
    let fixture = Fixture::new("missing")?;
    fixture.record_incomplete_exchange().await?;
    let refusal = fixture
        .continuation(fixture.input.clone())?
        .request_input("use the tool", true)
        .err()
        .ok_or_else(|| "missing terminal evidence was accepted".to_owned())?;
    assert!(refusal.contains("no durable terminal output"));
    Ok(())
}

#[tokio::test]
async fn new_input_after_failed_tool_preserves_uncertainty_without_replay() -> Result<(), String> {
    let mut fixture = Fixture::new("failed-tool-new-input")?;
    fixture.record_exchange_failure(false, false, true).await?;
    let next: MessageId = "msg_after_failed_tool"
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    promote_test_input(
        fixture.inbox()?,
        &fixture.session,
        &next,
        "inspect current state",
    )?;
    let expected = fixture
        .continuation(next.clone())?
        .request_input("inspect current state", false)?;
    assert_eq!(expected.len(), 4);
    assert!(
        matches!(expected.get(2), Some(CodexInputItem::Message(message))
        if message.role == MessageRole::Assistant
        && message.content.contains("call_d2a_read")
        && message.content.contains("effects are unknown"))
    );
    assert!(expected.iter().all(|item| matches!(
        item,
        CodexInputItem::Message(_) | CodexInputItem::AssistantResponseStart
    )));
    assert!(
        fixture
            .continuation(fixture.input.clone())?
            .request_input("use the tool", true)
            .is_err(),
        "old tool continuation resurrected"
    );
    assert!(
        fixture
            .continuation(fixture.input.clone())?
            .request_input("use the tool", false)
            .is_err(),
        "old input acquired uncertain context"
    );
    fixture.close();
    assert_eq!(
        fixture
            .reopen(next.clone())?
            .request_input("inspect current state", false)?,
        expected
    );
    assert!(
        fixture
            .reopen(next)?
            .request_input("inspect current state", true)
            .is_err(),
        "historical uncertainty authorized tool continuation"
    );
    Ok(())
}

#[tokio::test]
async fn new_input_cannot_hide_an_unsettled_tool_step() -> Result<(), String> {
    let fixture = Fixture::new("live-tool-new-input")?;
    fixture.record_incomplete_exchange().await?;
    let next: MessageId = "msg_after_live_tool"
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    promote_test_input(fixture.inbox()?, &fixture.session, &next, "new work")?;
    let error = fixture
        .continuation(next)?
        .request_input("new work", false)
        .err()
        .ok_or("an unsettled tool Step was hidden")?;
    assert!(error.contains("no durable terminal output"));
    Ok(())
}

/// R5: an unreadable terminal row is no evidence. The next prompt continues,
/// the call reads as having no outcome, and the row gets its own notice.
#[tokio::test]
async fn unreadable_terminal_row_degrades_with_notice() -> Result<(), String> {
    for (label, corrupt) in [
        ("unreadable-json", "{"),
        ("unreadable-fact", r#"{"call":"call_d2a_read"}"#),
        // A recognized outcome kind missing its required fields.
        (
            "unreadable-kind",
            r#"{"attempt":"x","call":"call_d2a_read","outcome":{"kind":"cancelled"}}"#,
        ),
    ] {
        let mut fixture = Fixture::new(label)?;
        fixture.record_exchange().await?;
        let next: MessageId = "msg_after_unreadable"
            .parse()
            .map_err(|error: grapt_types::IdError| error.to_string())?;
        promote_test_input(fixture.inbox()?, &fixture.session, &next, "keep going")?;
        fixture.close();
        super::raw_conn(&fixture)?
            .execute(
                "UPDATE event SET data = ?1 WHERE type = 'session.tool.terminal.1'",
                [corrupt],
            )
            .map_err(|error| error.to_string())?;
        let (input, _) = fixture
            .reopen(next.clone())?
            .request_with_identity("keep going", false)?;
        let text = |needle: &str| {
            input.iter().any(|item| {
                matches!(item,
            CodexInputItem::Message(message) if message.content.contains(needle))
            })
        };
        assert!(
            text("call_d2a_read has no readable recorded outcome"),
            "{input:?}"
        );
        assert!(text("recorded outcome is unreadable"), "{input:?}");
        // A row that still names its call keeps that call listed, as failed.
        let reopened = fixture.reopen(next)?;
        let listed = writer_history(
            reopened.test_gateway(),
            &reopened.artifacts,
            &fixture.session,
            None,
            None,
            None,
        )?;
        let listed: serde_json::Value =
            serde_json::from_slice(&listed).map_err(|e| e.to_string())?;
        let named = listed["calls"].as_array().map(Vec::len) == Some(1);
        assert_eq!(named, label != "unreadable-json", "{listed}");
        assert!(
            !named || listed["calls"][0]["outcome"] == "failed",
            "{listed}"
        );
    }
    Ok(())
}

/// A SESSION WITH AN MCP EXCHANGE REOPENS WITH THAT EXCHANGE INTACT.
///
/// The continuation fix made a recorded qualified name reconstructable while
/// planning the NEXT Step. Reopening is a different entry into the same
/// reconstruction — a user closing the client and coming back — and it reads
/// the same durable rows through the same `stored_calls`. So it needs its own
/// witness: a fix that worked only on the continue path would leave a reopened
/// Session unable to see the tool call it had just made.
///
/// The tool name here is the qualified `journey_journey_echo`, which is what
/// the live journeys record, and it must survive the round trip unchanged
/// rather than being normalised to some built-in.
#[tokio::test]
async fn a_reopened_session_retains_its_mcp_tool_exchange() -> Result<(), String> {
    let mut fixture = Fixture::new("reopen-mcp")?;
    fixture
        .record_exchange_named(
            true,
            false,
            false,
            "journey_journey_echo",
            "journey_journey_echo",
        )
        .await?;
    fixture.close();

    let reopened = fixture.reopen(fixture.input.clone())?;
    let context = reopened.request_input("use the tool", true)?;

    let Some(CodexInputItem::ToolCall { call, tool, .. }) = context.get(2) else {
        return Err("the reopened history lost its tool call".to_owned());
    };
    assert_eq!(call.as_str(), "call_d2a_read");
    assert_eq!(
        tool.as_str(),
        "journey_journey_echo",
        "the reopened history must carry the recorded qualified name, unaltered"
    );
    Ok(())
}

/// A forked child's first prompt opens its turn even when an effort update
/// precedes it: the turn start comes before the update, so the update is not
/// cached as inherited prefix and turn context lands after the prompt.
#[test]
fn a_forked_childs_turn_starts_before_its_prompts_effort_update() -> Result<(), String> {
    struct NoCalls;
    impl crate::response_order::CallPositions for NoCalls {
        fn sequence(&self, _: &grapt_types::ToolCallId) -> Option<grapt_types::EventSeq> {
            None
        }
    }
    let user = |text: &str| {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: text.to_owned(),
        })
    };
    let rows = vec![(3, user("parent ask")), (7, user("child prompt"))];
    let response_order = response_order::ResponseOrder::prepare(&rows, &[], &NoCalls)
        .map_err(|error| error.to_string())?;
    let context = RequestContext {
        current_input: 7,
        child_input: Some(7),
        ceiling: 8,
        identity: None,
        rows,
        response_order,
        efforts: [(7, grapt_provider::ReasoningEffort::High)].into(),
        summary: None,
        original_users: false,
        provider: Vec::new(),
        prefix: Vec::new(),
        retained_users: 0,
        trimmable_failed_users: std::collections::BTreeSet::new(),
        omitted_failed_users: std::collections::BTreeSet::new(),
        shortened_retained_users: std::collections::BTreeSet::new(),
        reference: None,
        mail: std::collections::BTreeSet::new(),
        first_user: None,
    };
    let positioned = context.into_positioned_input();
    let shape: Vec<_> = positioned
        .iter()
        .map(|(seq, item)| match item {
            CodexInputItem::UserTurnStart => "turn-start".to_owned(),
            CodexInputItem::EffortUpdate(_) => format!("effort@{seq:?}"),
            CodexInputItem::Message(message) => format!("{}@{seq:?}", message.content),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        shape,
        [
            "parent ask@Some(3)",
            "turn-start",
            "effort@Some(7)",
            "child prompt@Some(7)"
        ],
        "the child's turn start must precede its prompt's effort update"
    );
    Ok(())
}

/// An effort update is positioned beside its input but is no durable row: a
/// summary's retained rows never carry it, and send adds it again. It is
/// therefore among the items a compaction's rebuilt request is sized with.
#[test]
fn an_effort_update_is_counted_beside_a_rebuilt_history() -> Result<(), String> {
    let (continuation, _scratch) = DurableContinuation::empty_for_test("effort-overlay")?;
    let redeemer = grapt_provider::CompactionTarget::of(
        &projection_target()?,
        grapt_provider::ProtocolFamily::ChatGptCodex,
    )
    .with_effort_policy(grapt_provider::EffortPolicy {
        mode: grapt_provider::EffortMode::Chronological,
        default: Some(grapt_provider::ReasoningEffort::High),
    });
    let this = continuation.clone();
    let (input, _, _, _, overlay) = on_test_writer(&continuation.gateway, move |inbox| {
        request_context::request_with_instructions_recovery(
            &this.config(Some(&redeemer)),
            &EngineToolOutputHost,
            inbox,
            "hello",
            false,
            &[],
        )
    })
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    let effort = CodexInputItem::EffortUpdate(grapt_provider::ReasoningEffort::High);
    assert!(input.contains(&effort), "{input:?}");
    assert_eq!(overlay, vec![effort]);
    Ok(())
}

/// Replay recomputes effort updates only from the turns a compaction leaves,
/// so only those it emits again are counted beside a rebuilt history: the
/// effort the current turn runs at, never one an earlier turn changed to.
/// That holds whether the current input states its effort itself or runs at
/// one an earlier turn established, and an input later in the turn keeps its
/// own update.
#[test]
fn only_the_effort_a_rebuilt_history_replays_is_counted_beside_it() {
    use grapt_provider::ReasoningEffort::{High, Low, Medium};
    let user = |text: &str| {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: text.to_owned(),
        })
    };
    let assistant = CodexInputItem::Message(InputMessage {
        role: MessageRole::Assistant,
        content: "done".to_owned(),
    });
    let effort = CodexInputItem::EffortUpdate;
    let changed = vec![
        effort(Low),
        user("first"),
        assistant.clone(),
        effort(Medium),
        user("second"),
        assistant.clone(),
        effort(High),
        user("current"),
        assistant.clone(),
    ];
    assert_eq!(
        crate::continuation::effort::surviving(&changed, 8),
        vec![effort(High)]
    );
    let established = vec![
        effort(Low),
        user("first"),
        assistant.clone(),
        effort(Medium),
        user("second"),
        assistant.clone(),
        user("current"),
        assistant.clone(),
        effort(High),
        user("steer"),
    ];
    assert_eq!(
        crate::continuation::effort::surviving(&established, 7),
        vec![effort(Medium), effort(High)]
    );
    assert!(crate::continuation::effort::surviving(&[user("current")], 1).is_empty());
}
