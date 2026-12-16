use super::*;

async fn owner(
    fixture: &Fixture,
    step: u32,
) -> Result<DurableAttemptOwner<'static, FilesystemArtifactStore, NoLiveSubscribers>, String> {
    let mut owner = DurableAttemptOwner::elect_owned(
        fixture.inbox()?.clone(),
        open_artifacts(&fixture.artifact_root)?,
        Arc::new(FixedClock),
        Arc::new(CountingIds(AtomicU64::new(u64::from(step) * 10_000))),
        NoLiveSubscribers,
        fixture.session.clone(),
        StepNumber::new(step).ok_or("step")?,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: PhysicalAttemptId::new(format!("accumulation-{step}")).ok_or("attempt")?,
        })
        .await
        .map_err(|e| e.to_string())?;
    Ok(owner)
}

async fn call(
    owner: &mut DurableAttemptOwner<'_, FilesystemArtifactStore, NoLiveSubscribers>,
    name: &str,
    children: usize,
    output: &ToolTerminalArtifact,
) -> Result<ToolCallId, String> {
    let parent = ToolCallId::new(name).ok_or("parent")?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: parent.clone(),
                tool: if children == 0 { READ_TOOL } else { "execute" }.to_owned(),
                input: "{}".to_owned(),
                execution: ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await
        .map_err(|e| e.to_string())?;
    for index in 0..children {
        let child = ToolCallId::new(format!("{name}-child-{index}")).ok_or("child")?;
        owner
            .commit(DurableFact::NestedToolCalled {
                parent: parent.clone(),
                call: child.clone(),
                tool: grapt_types::ToolDefinitionId::new("image").ok_or("tool")?,
                catalog: grapt_types::ToolSchemaVersion::new("catalog-1").ok_or("catalog")?,
                input: grapt_runtime::BoundedToolInput::new(b"{}".to_vec())
                    .map_err(|e| e.to_string())?,
            })
            .await
            .map_err(|e| e.to_string())?;
        owner
            .commit(DurableFact::ToolTerminal {
                call: child,
                outcome: ToolTerminalOutcome::Completed {
                    output: if index == 0 {
                        Some(output.clone())
                    } else {
                        None
                    },
                },
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    owner
        .commit(DurableFact::ToolTerminal {
            call: parent.clone(),
            outcome: ToolTerminalOutcome::Completed { output: None },
        })
        .await
        .map_err(|e| e.to_string())?;
    Ok(parent)
}

fn file_output(fixture: &Fixture) -> Result<ToolTerminalArtifact, String> {
    let binary = fixture
        .artifacts()?
        .capture(
            Cursor::new([0xff, 0xfe]),
            CaptureBound::new(1024, 1024).ok_or("bound")?,
            ArtifactKind::CapturedOutput,
            Sensitivity::SecretBearing,
        )
        .map_err(|e| e.to_string())?;
    let reference = binary.reference();
    let envelope = serde_json::json!({"artifacts":[{"id":reference.id().as_str(),
        "digest":reference.digest().as_str(),"length":reference.length(),
        "mimeType":"image/png","sensitivity":"secret-bearing"}]});
    let output = fixture
        .artifacts()?
        .capture(
            Cursor::new(envelope.to_string().into_bytes()),
            CaptureBound::new(4096, 4096).ok_or("bound")?,
            ArtifactKind::CapturedOutput,
            Sensitivity::SecretBearing,
        )
        .map_err(|e| e.to_string())?;
    ToolTerminalArtifact::new(output.reference().clone(), output.disposition())
        .ok_or("output".into())
}

/// The tool calls a continuation hands the model, in request order.
fn requested_calls(items: &[CodexInputItem]) -> Vec<ToolCallId> {
    items
        .iter()
        .filter_map(|item| match item {
            CodexInputItem::ToolCall { call, .. } => Some(call.clone()),
            _ => None,
        })
        .collect()
}

/// Create the listed parent session from the shared identity sequence.
fn create_parent_session(fixture: &Fixture, ids: &Arc<CountingIds>) -> Result<SessionId, String> {
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_nested_fork").ok_or("project")?,
        "/work/nested-fork",
        "nested-fork",
    )
    .map_err(|e| e.to_string())?;
    let ids = Arc::clone(ids);
    fixture.on_writer(move |inbox| {
        let authorities = grapt_types::DeterministicAuthorities::new(&FixedClock, &*ids);
        let mut listed = grapt_session::SessionListProjector;
        grapt_session::create_session(inbox.store_mut(), &authorities, &seed, &mut [&mut listed])
            .map(|created| created.session)
            .map_err(|e| e.to_string())
    })?
}

/// Fork the fixture's session through the lifecycle owner.
fn fork_parent(fixture: &Fixture, ids: &Arc<CountingIds>) -> Result<SessionId, String> {
    let (ids, session) = (Arc::clone(ids), fixture.session.clone());
    fixture.on_writer(move |inbox| {
        let authorities = grapt_types::DeterministicAuthorities::new(&FixedClock, &*ids);
        let mut projector = grapt_session::inbox::InboxProjector;
        grapt_session::fork_session(
            inbox.store_mut(),
            &authorities,
            &session,
            &mut [&mut projector],
        )
        .map(|forked| forked.session)
        .map_err(|e| e.to_string())
    })?
}

/// Settle step 2 with one top-level call that made two nested calls.
async fn record_top_call_with_nested(fixture: &Fixture) -> Result<ToolCallId, String> {
    let output = file_output(fixture)?;
    let mut step = owner(fixture, 2).await?;
    let top = call(&mut step, "fork-top", 2, &output).await?;
    step.commit(DurableFact::StepEnded {
        finish: FinishReason::ToolCalls,
    })
    .await
    .map_err(|e| e.to_string())?;
    drop(step);
    Ok(top)
}

/// How many tool terminals `session`'s own aggregate holds, read on `gateway`.
fn tool_terminals(gateway: &InboxGateway, session: &SessionId) -> Result<i64, String> {
    let session = session.clone();
    on_test_writer(gateway, move |inbox| {
        inbox
            .store()
            .connection()
            .query_row(
                "SELECT count(*) FROM event WHERE aggregate_id = ?1
                 AND type = 'session.tool.terminal.1'",
                [session.as_str()],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())
    })?
}

/// What the fork's continuation must show after the parent: the parent's
/// top-level calls, no nested call, and no work run again.
struct ForkExpectation<'a> {
    child: &'a SessionId,
    parent_calls: &'a [ToolCallId],
    nested: &'a [ToolCallId],
    copied: i64,
}

/// Compact and continue the fork, then check it against `expected`.
fn assert_fork_continues_with_top_level_calls(
    continuation: &DurableContinuation,
    reopened: bool,
    expected: &ForkExpectation<'_>,
) -> Result<(), String> {
    // Compacting the fork reads its settled tool calls through the
    // model-terminal and recent-window consumers, which tell nested from
    // top-level only by the classification row in the fork's own aggregate.
    let cut = grapt_types::CompactionId::new("nested-fork-cut").ok_or("compaction")?;
    continuation
        .prepare_summary("continue in the fork", &cut, 128_000)
        .map_err(|error| format!("compacting the fork refused (reopened: {reopened}): {error}"))?;
    let request = continuation.request_input("continue in the fork", false)?;
    let calls = requested_calls(&request);
    assert_eq!(
        calls, expected.parent_calls,
        "the fork's next turn hands the model other calls than the parent's (reopened: {reopened})"
    );
    for call in expected.nested {
        assert!(
            !calls.contains(call),
            "the fork hands the model nested call {} as its own (reopened: {reopened})",
            call.as_str()
        );
    }
    assert_eq!(
        tool_terminals(continuation.test_gateway(), expected.child)?,
        expected.copied,
        "continuing the fork ran parent work again"
    );
    Ok(())
}

/// A parent whose top-level call made nested calls is forked through the
/// lifecycle owner, as the product's fork route does. The fork's next turn
/// goes through the real continuation consumer, before and after the store
/// reopens: it carries the parent's top-level call and result, never a nested
/// call as one the model made, and runs nothing again.
#[tokio::test]
async fn a_fork_of_a_nested_tool_session_continues_with_only_top_level_calls() -> Result<(), String>
{
    let mut fixture = Fixture::new("nested-fork")?;
    // One identity sequence across the creation and the fork.
    let ids = Arc::new(CountingIds(AtomicU64::new(0x7100_0000)));
    fixture.session = create_parent_session(&fixture, &ids)?;
    fixture.record_exchange().await?;
    let top = record_top_call_with_nested(&fixture).await?;
    let nested: Vec<ToolCallId> = (0..2)
        .map(|index| ToolCallId::new(format!("fork-top-child-{index}")).ok_or("child"))
        .collect::<Result<_, _>>()?;

    let parent_calls = requested_calls(
        &fixture
            .continuation(fixture.input.clone())?
            .request_input("use the tool", false)?,
    );
    assert!(parent_calls.contains(&top));

    let child = fork_parent(&fixture, &ids)?;
    let next = "msg_nested_fork_next"
        .parse::<MessageId>()
        .map_err(|e| e.to_string())?;
    promote_test_input(fixture.inbox()?, &child, &next, "continue in the fork")?;
    let expected = ForkExpectation {
        child: &child,
        parent_calls: &parent_calls,
        nested: &nested,
        copied: tool_terminals(fixture.inbox()?, &child)?,
    };

    for reopened in [false, true] {
        let continuation = if reopened {
            fixture.close();
            fixture.session = child.clone();
            fixture.reopen(next.clone())?
        } else {
            DurableContinuation::new(
                fixture.inbox()?.clone(),
                Arc::clone(fixture.artifacts()?),
                child.clone(),
                next.clone(),
            )
        };
        assert_fork_continues_with_top_level_calls(&continuation, reopened, &expected)?;
    }
    Ok(())
}
