use super::super::test_support::on_test_writer;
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

pub(super) async fn accumulated(
    compact: bool,
    nested: bool,
) -> Result<(Fixture, ToolCallId, ToolCallId), String> {
    let fixture = Fixture::new("accumulation")?;
    fixture.record_exchange().await?;
    let output = file_output(&fixture)?;
    let mut before = owner(&fixture, 2).await?;
    let old = call(
        &mut before,
        "old-call",
        if nested { 64 } else { 0 },
        &output,
    )
    .await?;
    for index in 0..if nested { 1 } else { 119 } {
        call(
            &mut before,
            &format!("prior-{index}"),
            if nested { 64 } else { 0 },
            &output,
        )
        .await?;
    }
    before
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|e| e.to_string())?;
    drop(before);
    let mut after = owner(&fixture, 3).await?;
    if compact {
        let continuation = fixture.continuation(fixture.input.clone())?;
        let id = grapt_types::CompactionId::new("accumulation-cut").ok_or("compaction")?;
        let selected = continuation.prepare_summary("use the tool", &id, 128_000)?;
        assert!(selected.removed_bytes > 0);
        super::summary_tests::commit_selection(&fixture, &selected, id)?;
    }
    let current = call(
        &mut after,
        "current-call",
        if nested { 2 } else { 0 },
        &output,
    )
    .await?;
    if !nested {
        for index in 0..12 {
            call(&mut after, &format!("later-{index}"), 0, &output).await?;
        }
    }
    after
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|e| e.to_string())?;
    drop(after);
    Ok((fixture, old, current))
}

#[tokio::test]
async fn completed_effects_do_not_limit_session_lifetime_or_target_history() -> Result<(), String> {
    for nested in [false, true] {
        let (mut fixture, old, current) = accumulated(true, nested).await?;
        let input = fixture.input.clone();
        for restarted in [false, true] {
            let continuation = if restarted {
                fixture.close();
                fixture.reopen(input.clone())?
            } else {
                fixture.continuation(input.clone())?
            };
            let request = continuation.request_input("use the tool", false)?;
            assert!(request.iter().any(
                |item| matches!(item, CodexInputItem::ToolCall {call,..} if call == &current)
            ));
            // Recent completed calls can remain exact and, when a large middle
            // step compacts, the leading warm exchange stays verbatim; the
            // compacted exchange still leaves active context without losing its
            // durable history.
            let compacted = if nested {
                "call_d2a_read"
            } else {
                old.as_str()
            };
            assert!(!request.iter().any(|item| matches!(
                item,
                CodexInputItem::ToolCall { call, .. } if call.as_str() == compacted
            )));
            let count: i64 = on_test_writer(continuation.test_gateway(), |inbox| {
                inbox
                    .store()
                    .connection()
                    .query_row(
                        "SELECT count(*) FROM event WHERE type = 'session.tool.terminal.1'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| e.to_string())
            })??;
            assert!(count > 128, "must cross the reported lifetime boundary");
            for (target, expected) in [(&old, 64), (&current, 2)] {
                let projection = writer_tool_projection(
                    continuation.test_gateway(),
                    &continuation.artifacts,
                    &fixture.session,
                    target,
                )?;
                assert!(projection.settled);
                if nested {
                    assert_eq!(
                        projection.progress.ok_or("progress missing")?.calls().len(),
                        expected
                    );
                    assert_eq!(projection.files.len(), 1);
                    assert!(
                        files::content(&projection.files[0], &continuation.artifacts)?
                            .contains("image/png")
                    );
                    let child =
                        ToolCallId::new(format!("{}-child-0", target.as_str())).ok_or("child")?;
                    let session = fixture.session.clone();
                    assert_eq!(
                        on_test_writer(continuation.test_gateway(), move |inbox| {
                            progress::parent(inbox.store(), &session, &child)
                        })??,
                        Some(target.clone())
                    );
                } else {
                    assert!(projection.progress.is_none());
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn pre_compaction_unresolved_effects_still_quarantine_after_restart() -> Result<(), String> {
    for unknown in [false, true] {
        let (mut fixture, _, _) = accumulated(false, true).await?;
        let mut lost = owner(&fixture, 4).await?;
        let child = ToolCallId::new("lost-child").ok_or("child")?;
        lost.commit(DurableFact::NestedToolCalled {
            parent: ToolCallId::new("lost-parent").ok_or("parent")?,
            call: child.clone(),
            tool: grapt_types::ToolDefinitionId::new("effect").ok_or("tool")?,
            catalog: grapt_types::ToolSchemaVersion::new("catalog-1").ok_or("catalog")?,
            input: grapt_runtime::BoundedToolInput::new(b"{}".to_vec())
                .map_err(|e| e.to_string())?,
        })
        .await
        .map_err(|e| e.to_string())?;
        if unknown {
            lost.commit(DurableFact::ToolTerminal {
                call: child,
                outcome: ToolTerminalOutcome::Failed {
                    reason: grapt_types::ToolFailureReason::EffectUnknown,
                    detail: None,
                },
            })
            .await
            .map_err(|e| e.to_string())?;
        }
        drop(lost);
        let retained = owner(&fixture, 5).await?;
        drop(retained);
        let session = fixture.session.clone();
        let head: i64 = fixture.on_writer(move |inbox| {
            inbox.store().connection().query_row(
            "SELECT MAX(seq) FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1",
            [session.as_str()], |row|row.get(0)).map_err(|e|e.to_string())
        })??;
        let head = u64::try_from(head).map_err(|e| e.to_string())?;
        let id = grapt_types::CompactionId::new("unknown-cut").ok_or("compaction")?;
        // Stage a persisted cut past an unresolved effect through the normal
        // descriptor owner. Read-time safety cannot trust a summary to settle it.
        let selected = super::super::summarization::SummaryPreparation {
            text: String::new(),
            recent: Vec::new(),
            prefix: Vec::new(),
            tool_ledger_index: None,
            retained: Vec::new(),
            protected_minimum: Vec::new(),
            removed_bytes: 100,
            retained_bytes: 0,
            base_removed_bytes: 100,
            current_before_cut: None,
            preserved_prefix: Vec::new(),
            preserved_plan: Default::default(),
            quote: None,
            replaced: Vec::new(),
            previous_generation: None,
            source_epoch: grapt_types::ContextEpoch::FIRST,
            selection: super::super::retained::Selection {
                session: fixture.session.clone(),
                input: fixture.input.clone(),
                compaction: id.clone(),
                from: head,
                source_head: head,
                preserved_prefix_until: None,
                admission: None,
                server: None,
                summary_plan: None,
            },
        };
        super::summary_tests::commit_selection(&fixture, &selected, id)?;
        let input = fixture.input.clone();
        fixture.close();
        let continuation = fixture.reopen(input)?;
        let (artifacts, session, current) = (
            Arc::clone(&continuation.artifacts),
            continuation.session.clone(),
            continuation.input.clone(),
        );
        assert!(on_test_writer(
            continuation.test_gateway(),
            move |inbox| {
                super::super::retained::RetainedContext::load(inbox, &artifacts, &session, &current)
                    .map(|retained| retained.is_some())
                    .map_err(|error| error.to_string())
            }
        )??);
        let request = continuation.request_input("use the tool", false);
        if unknown {
            // A recorded unknown outcome admits a warned prompt; only a start
            // with no terminal remains quarantine past the cut.
            request?;
            continue;
        }
        let error = request.err().ok_or("unresolved effect was ignored")?;
        assert_eq!(
            error,
            crate::application::orphaned_effects::ORPHANED_REFUSAL
        );
    }
    Ok(())
}
