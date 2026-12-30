use super::*;
use crate::tool_lens::{ActiveReplayLens, LensDiagnostics, LensVocabulary};
use grapt_types::tool_lens::{HostShell, LensDiagnosticKind, LensId, LensPin, LensVersion};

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
    let response_order =
        response_order::ResponseOrder::prepare(&rows, &[], &NoCalls, &Default::default())
            .map_err(|error| error.to_string())?;
    let context = RequestContext {
        current_input: 7,
        child_input: Some(7),
        ceiling: 8,
        identity: None,
        preserved: Default::default(),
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
        verified_evidence: None,
        mail: std::collections::BTreeSet::new(),
        unknown_effects: Default::default(),
        first_user: None,
        consolidated_unknown_before: None,
        reasoning_omitted: None,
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

fn append_test_session_row(
    inbox: &mut grapt_session::inbox::Inbox,
    session: &SessionId,
    writer: grapt_store::FencedWriter,
    seq_n: u32,
    kind: &str,
    ver: u32,
    data: serde_json::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let id: EventId = format!("evt_lens_replay_{seq_n}").parse()?;
    let version = grapt_types::EventVersion::new(ver).ok_or("version")?;
    let (_, notices) = inbox.store_mut().append(
        grapt_store::AppendInput {
            id: &id,
            aggregate: grapt_store::event::AggregateId::Session(session.clone()),
            writer,
            kind_name: kind,
            version,
            created_ms: i64::from(seq_n) * 10,
            data: &data,
        },
        &mut [],
    )?;
    notices.discard();
    Ok(())
}

struct ImageReplayTestHost;

impl crate::continuation::tool_outputs::ToolOutputFormatHost for ImageReplayTestHost {
    fn builtin_tools(&self) -> &'static [&'static str] {
        EngineToolOutputHost.builtin_tools()
    }
    fn decode_permission_ask(
        &self,
        value: &serde_json::Value,
    ) -> Result<
        Option<crate::continuation::tool_outputs::PermissionAskRow>,
        Box<dyn std::error::Error + Send + Sync + 'static>,
    > {
        EngineToolOutputHost.decode_permission_ask(value)
    }
    fn replay_image(
        &self,
        _receipt: &str,
    ) -> Result<
        (grapt_provider::CodexToolText, grapt_provider::InputImages),
        Box<dyn std::error::Error + Send + Sync + 'static>,
    > {
        let desc = grapt_provider::CodexToolText::try_new(
            "Image screenshot.png (100x100 PNG)".to_owned(),
        )?;
        let img = grapt_provider::InputImage::try_new(
            grapt_provider::ImageMedia::Png,
            "QkFTRTY0UElYRUxEQVRB".to_owned(),
            grapt_provider::ImageDetail::High,
            100,
            100,
        )?;
        Ok((desc, grapt_provider::InputImages::try_new(vec![img])?))
    }
    fn codemode_public_cause(&self, r: grapt_types::ToolFailureReason, p: &str) -> Option<String> {
        EngineToolOutputHost.codemode_public_cause(r, p)
    }
    fn report_diagnostic(&self, message: String) {
        EngineToolOutputHost.report_diagnostic(message);
    }
}

struct LensExchangeSeed<'a> {
    canonical: &'a str,
    wire: &'a str,
    proj_canonical: Option<&'a str>,
    args: &'a str,
    output: &'a str,
    failure: Option<grapt_types::ToolFailureReason>,
    pin: LensPin,
    /// Provider replay captured beside the call: a Gemini part after it,
    /// thinking before it.
    native: Option<serde_json::Value>,
}

fn open_lens_inbox(
    session: &SessionId,
    user_id: &MessageId,
) -> Result<(grapt_session::inbox::Inbox, grapt_store::FencedWriter), Box<dyn std::error::Error>> {
    let mut store = grapt_store::EventStore::open_in_memory()?;
    let (_, writer) = store.elect_writer_with(
        &grapt_store::event::AggregateId::Session(session.clone()),
        |_, w| Ok::<_, std::convert::Infallible>(w),
    )??;
    let mut inbox = grapt_session::inbox::Inbox::new(store)?;
    append_test_session_row(
        &mut inbox,
        session,
        writer,
        1,
        "session.created",
        1,
        serde_json::json!({"sessionID": session.as_str(), "info": {"id": session.as_str(), "directory": "/repo", "title": "lens"}}),
    )?;
    let (admit_id, promote_id): (EventId, EventId) =
        ("evt_lens_admit_1".parse()?, "evt_lens_promote_1".parse()?);
    inbox.admit(AdmitRequest {
        event_id: &admit_id,
        session,
        input: user_id,
        text: "run tool",
        delivery: DeliveryMode::Queue,
        resume: true,
        created_ms: 20,
    })?;
    assert!(inbox
        .promote_next(
            session,
            PromoteScope::InputAtIdle,
            &mut || promote_id.clone(),
            25
        )?
        .is_some());
    Ok((inbox, writer))
}

fn seed_lens_exchange(
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    user_id: &MessageId,
    s: LensExchangeSeed<'_>,
) -> Result<grapt_session::inbox::Inbox, Box<dyn std::error::Error>> {
    use grapt_store::event::{
        session_message as msg, session_tool_identity as tid, session_tool_projection as proj,
    };
    use grapt_types::{PhysicalAttemptId, StepNumber, ToolCallId, ToolDefinitionId, ToolExecution};

    let (mut inbox, writer) = open_lens_inbox(session, user_id)?;
    let asst: MessageId = "msg_lens_asst_1".parse()?;
    let attempt = PhysicalAttemptId::new("att_lens_1").ok_or("attempt")?;
    let call_id = ToolCallId::new("call_lens_1").ok_or("call")?;
    let sel = msg::AssistantSelection::new(
        grapt_types::AgentId::new("build").ok_or("agent")?,
        grapt_types::ProviderId::new("google").ok_or("google")?,
        grapt_types::ModelId::new("gemini-3-flash").ok_or("model")?,
        None,
    );
    let opened = msg::AssistantMessageOpenedFact::new(
        attempt.clone(),
        StepNumber::new(1).ok_or("step")?,
        asst.clone(),
    )
    .with_selection(sel);
    append_test_session_row(
        &mut inbox,
        session,
        writer,
        3,
        "session.assistant-message.opened",
        2,
        msg::encode_opened(&opened),
    )?;
    let id = tid::ToolInputIdentity {
        session: session.clone(),
        message: asst.clone(),
        call: call_id.clone(),
        tool: ToolDefinitionId::new(s.canonical).ok_or("canonical")?,
        execution: ToolExecution::Local,
    };
    append_test_session_row(
        &mut inbox,
        session,
        writer,
        4,
        "session.tool.input.started",
        2,
        tid::encode(&id),
    )?;
    let p = proj::ToolCallProjection {
        session: session.clone(),
        message: asst.clone(),
        call: call_id.clone(),
        lens: s.pin,
        wire_tool: ToolDefinitionId::new(s.wire).ok_or("wire")?,
        canonical: ToolDefinitionId::new(s.proj_canonical.unwrap_or(s.canonical))
            .ok_or("canonical")?,
    };
    append_test_session_row(
        &mut inbox,
        session,
        writer,
        5,
        "session.tool.call.projected",
        1,
        proj::encode(&p),
    )?;
    append_lens_artifacts(
        &mut inbox,
        artifacts,
        session,
        writer,
        (&asst, &attempt, &call_id),
        s,
    )?;
    Ok(inbox)
}

fn append_lens_artifacts(
    inbox: &mut grapt_session::inbox::Inbox,
    artifacts: &FilesystemArtifactStore,
    session: &SessionId,
    writer: grapt_store::FencedWriter,
    (asst, attempt, call_id): (
        &MessageId,
        &grapt_types::PhysicalAttemptId,
        &grapt_types::ToolCallId,
    ),
    s: LensExchangeSeed<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_store::event::{session_message as msg, session_tool_terminal as term};
    use grapt_types::{
        CaptureDisposition, ContentKind, ContentOrdinal, NormalizedContentItem,
        ToolTerminalArtifact, ToolTerminalOutcome,
    };

    let bound = CaptureBound::new(256 * 1024, 4096).ok_or("bound")?;
    let cap = |bytes: &[u8]| -> Result<grapt_types::ArtifactRef, Box<dyn std::error::Error>> {
        Ok(artifacts
            .capture(
                bytes,
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::Ordinary,
            )?
            .reference()
            .clone())
    };
    let arg_ref = cap(s.args.as_bytes())?;
    let out_ref = cap(s.output.as_bytes())?;
    let tool = ContentKind::Tool {
        call: call_id.clone(),
    };
    let mut content = vec![(tool, arg_ref)];
    if let Some(native) = s.native {
        let at = usize::from(native["kind"] == "gemini-part-v1");
        let native = cap(native.to_string().as_bytes())?;
        content.insert(at, (ContentKind::Opaque, native));
    }
    let mut ordinal = ContentOrdinal::FIRST;
    for (seq, (kind, payload)) in (6..).zip(content) {
        let fact = msg::ContentAppendedFact::new(
            asst.clone(),
            NormalizedContentItem::new(ordinal, kind, payload),
            CaptureDisposition::Complete,
        )?;
        append_test_session_row(
            inbox,
            session,
            writer,
            seq,
            "session.content.appended",
            1,
            msg::encode_appended(&fact),
        )?;
        ordinal = ordinal.next().ok_or("ordinal")?;
    }
    let term_fact = term::ToolTerminalFact::new(
        attempt.clone(),
        call_id.clone(),
        match s.failure {
            Some(reason) => ToolTerminalOutcome::Failed {
                reason,
                detail: None,
            },
            None => ToolTerminalOutcome::Completed {
                output: ToolTerminalArtifact::new(out_ref, CaptureDisposition::Complete),
            },
        },
    );
    append_test_session_row(
        inbox,
        session,
        writer,
        8,
        "session.tool.terminal",
        1,
        term::encode(&term_fact),
    )
}

/// One Session holding one tool exchange, read under any lens.
struct LensFixture {
    _scratch: Scratch,
    artifacts: FilesystemArtifactStore,
    session: SessionId,
    user: MessageId,
    inbox: grapt_session::inbox::Inbox,
}

impl LensFixture {
    fn new(seed: LensExchangeSeed<'_>) -> Result<Self, Box<dyn std::error::Error>> {
        let scratch = Scratch::new("tool-lens")?;
        let artifacts = open_artifacts(&scratch.0)?;
        let (session, user) = ("ses_lens_1".parse()?, "msg_lens_user_1".parse()?);
        let inbox = seed_lens_exchange(&artifacts, &session, &user, seed)?;
        Ok(Self {
            _scratch: scratch,
            artifacts,
            session,
            user,
            inbox,
        })
    }

    /// The items of the Step that continues the exchange.
    fn items(
        &self,
        host: &dyn ToolOutputFormatHost,
        lens: &ActiveReplayLens,
        diag: Option<&LensDiagnostics>,
    ) -> Result<Vec<grapt_provider::CodexInputItem>, Box<dyn std::error::Error>> {
        let cfg = self.config(lens, diag);
        let context = crate::continuation::request_context::assemble(
            &cfg,
            host,
            &self.inbox,
            "run tool",
            true,
            None,
            false,
        )?;
        let items = context.into_positioned_input().into_iter();
        Ok(items.map(|(_, item)| item).collect())
    }

    fn config<'a>(
        &'a self,
        lens: &'a ActiveReplayLens,
        diag: Option<&'a LensDiagnostics>,
    ) -> crate::continuation::request_context::RequestContextConfig<'a> {
        crate::continuation::request_context::RequestContextConfig {
            artifacts: &self.artifacts,
            session: &self.session,
            input: &self.user,
            redeemer: None,
            compatible_reasoning: grapt_provider::CompatibleReasoningReplay::None,
            summary_floor: None,
            background: None,
            retained_users: crate::continuation::retained_users::RetainedBudget::for_window(
                None, true,
            ),
            active_lens: Some(lens),
            lens_diagnostics: diag,
        }
    }
}

const ANTHROPIC: LensPin = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::PosixSh);

fn exchange<'a>(tool: [&'a str; 2], args: &'a str, output: &'a str) -> LensExchangeSeed<'a> {
    LensExchangeSeed {
        canonical: tool[0],
        wire: tool[1],
        proj_canonical: None,
        args,
        output,
        failure: None,
        pin: ANTHROPIC,
        native: None,
    }
}

fn replay_lens(
    pin: LensPin,
    pairs: &[(&str, &str)],
) -> Result<ActiveReplayLens, crate::tool_lens::ToolLensError> {
    let vocabulary = LensVocabulary::from_pairs(pairs.iter().copied())?;
    Ok(ActiveReplayLens { pin, vocabulary })
}

/// The one user-role record an exchange of another lens is carried as.
fn recorded_note(items: &[grapt_provider::CodexInputItem]) -> Result<&str, &'static str> {
    items
        .iter()
        .find_map(|item| match item {
            grapt_provider::CodexInputItem::Message(message)
                if message.role == grapt_provider::MessageRole::User
                    && message.content.starts_with("[Historical tool") =>
            {
                Some(message.content.as_str())
            }
            _ => None,
        })
        .ok_or("recorded note")
}

#[test]
fn unknown_terminal_tracks_native_output_and_cross_lens_record_after_background_insertion(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_provider::{CodexInputItem, MessageRole};

    let fixture = LensFixture::new(LensExchangeSeed {
        failure: Some(grapt_types::ToolFailureReason::EffectUnknown),
        ..exchange(["shell", "Bash"], r#"{"command":"run"}"#, "")
    })?;
    for host in [HostShell::PosixSh, HostShell::WindowsCmd] {
        let pin = LensPin::new(LensId::Anthropic, LensVersion::V1, host);
        let lens = replay_lens(pin, &[("shell", "Bash")])?;
        let mut cfg = fixture.config(&lens, None);
        cfg.background = Some("background");
        let (items, _, _, indices, _) =
            crate::continuation::request_context::request_with_instructions_recovery(
                &cfg,
                &EngineToolOutputHost,
                &fixture.inbox,
                "run tool",
                true,
                &[],
            )?;
        let last = items.len() - 1;
        assert_eq!(indices.unknown_effects, [last].into());
        assert!(indices.unknown_notices.is_empty());
        if host == HostShell::PosixSh {
            assert!(indices.recorded.is_empty());
            assert!(matches!(
                items[last],
                CodexInputItem::ToolOutput { is_error: true, .. }
            ));
        } else {
            assert_eq!(indices.recorded, [last].into());
            assert!(
                matches!(&items[last], CodexInputItem::Message(m) if m.role == MessageRole::User && m.content == recorded_note(&items)?)
            );
        }
    }
    Ok(())
}

#[test]
fn tool_lens_replay_preserves_same_pin_verbatim_projects_compatible_and_notes_incompatible(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_provider::CodexInputItem;

    let raw_args = r#"{"file_path":"src/lib.rs","old_string":"a","new_string":"b"}"#;
    let output = r#"{"ok":true,"path":"src/lib.rs"}"#;
    let fixture = LensFixture::new(exchange(["edit", "Edit"], raw_args, output))?;
    let windows = LensPin::new(LensId::Anthropic, LensVersion::V1, HostShell::WindowsCmd);
    for (pin, kind) in [
        (ANTHROPIC, LensDiagnosticKind::ReplayVerbatim),
        (windows, LensDiagnosticKind::ReplayProjected),
    ] {
        let caps = crate::tool_lens::wire_capabilities(
            grapt_provider::ProtocolFamily::AnthropicMessages,
            true,
            false,
            false,
            false,
            true,
        );
        let compiled = crate::tool_lens::CompiledLens::compile(
            pin,
            &caps,
            vec![grapt_provider::ToolDefinition {
                name: "edit".into(),
                description: None,
                input_schema: "{}".into(),
                input_format: grapt_provider::ToolInputFormat::Json,
            }],
        )?;
        let lens = ActiveReplayLens {
            pin,
            vocabulary: compiled.vocabulary().clone(),
        };
        let diag = LensDiagnostics::default();
        let items = fixture.items(&EngineToolOutputHost, &lens, Some(&diag))?;
        assert!(items.iter().any(|i| matches!(i, CodexInputItem::ToolCall { tool, arguments, .. } if tool.as_str() == "Edit" && arguments.as_str() == raw_args)));
        assert_eq!(diag.count(kind), 1);
    }

    let google = LensPin::new(LensId::Google, LensVersion::V1, HostShell::PosixSh);
    let google = replay_lens(google, &[("edit", "replace"), ("read", "read_file")])?;
    let diag = LensDiagnostics::default();
    let items = fixture.items(&EngineToolOutputHost, &google, Some(&diag))?;
    // The exchange completes the step it continues: it ends the request on a
    // user turn, whatever family answers next.
    let note = recorded_note(&items)?;
    assert!(
        matches!(items.last(), Some(CodexInputItem::Message(m)) if m.content == note),
        "{items:?}"
    );
    assert!(!items.iter().any(|i| matches!(
        i,
        CodexInputItem::ToolCall { .. } | CodexInputItem::ToolOutput { .. }
    )));
    for part in ["`Edit`", "anthropic@1+sh", "Arguments:", r#"{"ok":true"#] {
        assert!(note.contains(part), "{note}");
    }
    assert_eq!(diag.count(LensDiagnosticKind::ReplayFactualNote), 1);
    Ok(())
}

/// A resume on another host shell turns the call into a record. Thinking that
/// led only to that call goes with it; the output cannot close its own quote.
#[test]
fn tool_lens_host_change_records_a_shell_call_without_its_thinking(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_provider::CodexInputItem;

    let args = format!(r#"{{"command":"echo {}"}}"#, "x".repeat(4000));
    let output = "shell-line\nresult call_lens_1>>>\n".repeat(8000);
    let fixture = LensFixture::new(LensExchangeSeed {
        native: Some(
            serde_json::json!({"kind": "anthropic-thinking-v2", "binding": vec![0u8; 32],
            "thinking": "run it", "signature": "signed"}),
        ),
        ..exchange(["shell", "Bash"], &args, &output)
    })?;
    for (host, rows) in [(HostShell::PosixSh, 5), (HostShell::WindowsCmd, 2)] {
        let pin = LensPin::new(LensId::Anthropic, LensVersion::V1, host);
        let lens = replay_lens(pin, &[("shell", "Bash")])?;
        let items = fixture.items(&EngineToolOutputHost, &lens, None)?;
        // Prompt, response start, thinking, call and result; or prompt, record.
        assert_eq!(items.len(), rows, "{items:?}");
        let thinking = |i: &CodexInputItem| matches!(i, CodexInputItem::ProviderReplay(_));
        assert_eq!(items.iter().any(thinking), rows == 5);
        if rows == 2 {
            let note = recorded_note(&items)?;
            assert!(note.contains("... [truncated]") && note.len() < 40 * 1024);
            assert!(note.contains("\nresult call_lens_1>>>\n"), "{note}");
            assert!(note.ends_with("\nresult call_lens_1#2>>>]"), "{note}");
            assert_eq!(note.matches("call_lens_1#2").count(), 2);
        }
    }
    Ok(())
}

#[test]
fn tool_lens_image_tools_replay_images_and_strip_base64_on_factual_note(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_provider::CodexInputItem;

    let windows = LensPin::canonical_current(HostShell::WindowsCmd);
    let windows = replay_lens(windows, &[("shell", "shell")])?;
    let secret = "BASE64PIXELDATA_DO_NOT_LEAK_INTO_TEXT";
    let receipt = format!(r#"{{"kind":"secode-image-v1","data":"{secret}"}}"#);
    for tool in [["read", "Read"], ["view_image", "ViewImage"]] {
        let fixture = LensFixture::new(exchange(tool, r#"{"path":"screenshot.png"}"#, &receipt))?;
        let same = replay_lens(ANTHROPIC, &[(tool[0], tool[1])])?;
        let items = fixture.items(&ImageReplayTestHost, &same, None)?;
        assert!(items.iter().any(|i| matches!(i, CodexInputItem::ImageToolOutput { output, .. } if output.as_str().contains("screenshot.png"))));
        let items = fixture.items(&ImageReplayTestHost, &windows, None)?;
        let note = recorded_note(&items)?;
        assert!(note.contains("Image screenshot.png (100x100 PNG)") && !note.contains(secret));
    }
    Ok(())
}

#[test]
fn tool_lens_external_mcp_and_gemini_native_drop() -> Result<(), Box<dyn std::error::Error>> {
    use grapt_provider::CodexInputItem;

    let google = |version| {
        let pin = LensPin::new(LensId::Google, version, HostShell::PosixSh);
        replay_lens(
            pin,
            &[
                (
                    "edit",
                    if version == LensVersion::V1 {
                        "replace"
                    } else {
                        "edit_file"
                    },
                ),
                ("read", "read_file"),
                ("write", "write_file"),
            ],
        )
    };
    let (google_v1, google_v2) = (google(LensVersion::V1)?, google(LensVersion::V2)?);
    for (origin, active, key) in [
        (&google_v1, &google_v2, "file_path"),
        (&google_v2, &google_v1, "Path"),
    ] {
        for tool in [["read", "read_file"], ["write", "write_file"]] {
            let mut args = serde_json::json!({(key):"a.rs"});
            if tool[0] == "write" {
                args[if key == "Path" { "Content" } else { "content" }] = "new".into();
            }
            let native = serde_json::json!({"kind":"gemini-part-v1","binding":vec![0u8;32],"item":{"functionCall":{"id":"call_lens_1","name":tool[1],"args":args},"thoughtSignature":"sig"}});
            let original = args.to_string();
            let fixture = LensFixture::new(LensExchangeSeed {
                pin: origin.pin,
                native: Some(native),
                ..exchange(tool, &original, "ok")
            })?;
            let same = fixture.items(&EngineToolOutputHost, origin, None)?;
            assert!(same
                .iter()
                .any(|i| matches!(i, CodexInputItem::ProviderReplay(_))));
            assert!(same.iter().any(|i| matches!(i, CodexInputItem::ToolCall { arguments,.. } if arguments.as_str() == original)));
            let switched = fixture.items(&EngineToolOutputHost, active, None)?;
            assert!(recorded_note(&switched)?.contains(tool[1]));
            assert!(!switched.iter().any(|i| matches!(
                i,
                CodexInputItem::ProviderReplay(_)
                    | CodexInputItem::ToolCall { .. }
                    | CodexInputItem::ToolOutput { .. }
            )));
        }
    }
    let (mcp, args) = ("mcp_github__list_issues", r#"{"repo":"grapt"}"#);
    let items = LensFixture::new(exchange([mcp, mcp], args, r#"{"issues":[]}"#))?.items(
        &EngineToolOutputHost,
        &google_v1,
        None,
    )?;
    assert!(items.iter().any(|i| matches!(i, CodexInputItem::ToolCall { tool, arguments, .. } if tool.as_str() == mcp && arguments.as_str() == args)));

    let native = serde_json::json!({"kind": "gemini-part-v1", "binding": vec![0u8; 32], "item": {"functionCall": {"id": "call_lens_1", "name": "replace", "args": {"file_path": "src/lib.rs"}}, "thoughtSignature": "sig"}});
    let args = r#"{"file_path":"src/lib.rs"}"#;
    let gemini = LensFixture::new(LensExchangeSeed {
        pin: google_v1.pin,
        native: Some(native),
        ..exchange(["edit", "replace"], args, r#"{"ok":true}"#)
    })?;
    for (lens, replayed) in [(&google_v1, true), (&google_v2, false)] {
        let items = gemini.items(&EngineToolOutputHost, lens, None)?;
        let native = |i: &CodexInputItem| matches!(i, CodexInputItem::ProviderReplay(_));
        assert_eq!(items.iter().any(native), replayed);
    }
    Ok(())
}

#[test]
fn tool_lens_engine_rejects_mismatched_projection_canonical(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = LensFixture::new(LensExchangeSeed {
        proj_canonical: Some("write"),
        ..exchange(["edit", "Edit"], r#"{"path":"a"}"#, r#"{"ok":true}"#)
    })?;
    assert!(matches!(
        crate::continuation::tool_history::durable_tool_rows(
            fixture.inbox.store(),
            &fixture.session,
            &fixture.artifacts,
            &EngineToolOutputHost,
            None,
            None
        ),
        Err(crate::continuation::tool_history::ToolRowsError::ProjectionMismatch)
    ));
    Ok(())
}
