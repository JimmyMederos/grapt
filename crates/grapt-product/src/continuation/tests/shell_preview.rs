use super::*;

#[tokio::test]
async fn large_shell_context_is_stable_after_append_and_reopen_while_history_stays_exact(
) -> Result<(), String> {
    let mut fixture = Fixture::new("shell-preview-history")?;
    let bytes = format!(
        "HEAD{}TAIL\nCommand exited with code 0.",
        "campaign status row\n".repeat(27000)
    )
    .into_bytes();
    fixture
        .record_exchange_call(
            (true, false, false),
            "shell",
            "shell",
            &bytes,
            r#"{"command":"fixture campaign status"}"#,
        )
        .await?
        .ok_or("missing output")?;
    let continuation = fixture.continuation(fixture.input.clone())?;
    let before = continuation.request_input("use the tool", true)?;
    let preview = before
        .iter()
        .find_map(|item| match item {
            CodexInputItem::ToolOutput { output, .. } => Some(output.as_str().to_owned()),
            _ => None,
        })
        .ok_or("missing shell output")?;
    assert!(preview.len() <= 32 * 1024);
    assert!(preview.starts_with("HEAD"));
    assert!(preview.ends_with("Command exited with code 0."));
    let call = ToolCallId::new("call_d2a_read").ok_or("call")?;
    let projection = writer_tool_projection(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        &call,
    )?;
    assert_eq!(projection.output.as_bytes(), bytes);
    let mut recovered = String::new();
    let mut offset = 0;
    for _ in 0..16 {
        let page = writer_history(
            fixture.inbox()?,
            fixture.artifacts()?,
            &fixture.session,
            Some(&call),
            None,
            Some(offset),
        )?;
        let page: serde_json::Value = serde_json::from_slice(&page).map_err(|e| e.to_string())?;
        recovered.push_str(page["content"].as_str().ok_or("history content")?);
        match page["nextOffset"].as_u64() {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(recovered.as_bytes(), bytes);
    let next_id: MessageId = "msg_shell_preview_next"
        .parse()
        .map_err(|e: grapt_types::IdError| e.to_string())?;
    promote_test_input(fixture.inbox()?, &fixture.session, &next_id, "continue")?;
    let next = fixture.continuation(next_id.clone())?;
    let after = next.request_input("continue", false)?;
    assert!(
        after.starts_with(&before),
        "appending a user input changed the old shell prefix"
    );
    drop(next);
    drop(continuation);
    fixture.close();
    let reopened = fixture.reopen(next_id)?;
    assert_eq!(reopened.request_input("continue", false)?, after);
    Ok(())
}

#[test]
fn external_mcp_tool_outputs_bound_inline_and_point_to_history() -> Result<(), String> {
    use grapt_engine::continuation::shell_preview::{project, MAX_BYTES};
    use grapt_store::artifact::{
        ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, ReadBudget, Sensitivity,
    };

    let bounds = grapt_mcp::McpBounds::conservative().map_err(|e| e.to_string())?;
    let workspace = std::env::temp_dir().join(format!(
        "grapt-mcp-preview-workspace-{}",
        std::process::id()
    ));
    let artifact_root =
        std::env::temp_dir().join(format!("grapt-mcp-preview-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&artifact_root);
    std::fs::create_dir_all(&workspace).map_err(|e| e.to_string())?;
    let store = FilesystemArtifactStore::open(
        &artifact_root,
        b"mcp-preview-test-key".to_vec(),
        Box::new(grapt_store::SystemClock),
    )
    .map_err(|e| e.to_string())?;
    let bound = CaptureBound::new(1024 * 1024, 64 * 1024).ok_or("capture bound")?;

    let success_payload = format!("MCP_HEAD\n{}\nMCP_TAIL", "m".repeat(48_000));
    let error_payload = format!("MCP_ERR_HEAD\n{}\nMCP_ERR_TAIL", "e".repeat(48_000));
    for (is_error, payload) in [(false, &success_payload), (true, &error_payload)] {
        let raw = serde_json::json!({
            "content": [{"type": "text", "text": payload}],
            "isError": is_error,
        });
        let outcome = grapt_mcp::accept_call_up_to(bounds, &raw, bounds.max_frame_bytes())
            .map_err(|e| e.to_string())?;
        assert_eq!(outcome.is_error(), is_error);
        let full = outcome.text().to_owned();
        assert!(full.len() > MAX_BYTES);

        let captured = store
            .capture(
                std::io::Cursor::new(full.as_bytes()),
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::SecretBearing,
            )
            .map_err(|e| e.to_string())?;
        assert!(captured.disposition().is_complete());
        let page = store
            .fetch(
                captured.reference(),
                0,
                ReadBudget::new(1024 * 1024).ok_or("read budget")?,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(page.bytes(), full.as_bytes());

        let output = CodexToolText::try_new(full.clone()).map_err(|e| e.to_string())?;
        for id in ["mcp-call-1".to_owned(), "\"\\ESCAPE".repeat(2048)] {
            let call = ToolCallId::new(&id).ok_or("mcp call id")?;
            let preview = project(
                "mcp_demo_search",
                &call,
                &output,
                crate::tools::BUILTIN_TOOL_NAMES,
            )
            .map_err(|e| e.to_string())?;
            assert!(preview.as_str().len() <= MAX_BYTES);
            assert!(preview
                .as_str()
                .contains("[Tool output shortened for model context:"));
            assert!(!preview.as_str().contains("sha256:"));
            if id == "mcp-call-1" {
                assert!(preview
                    .as_str()
                    .contains("history({\"call\":\"mcp-call-1\",\"offset\":"));
            } else {
                assert!(preview.as_str().contains("history({}) to list"));
            }
            assert_eq!(
                project(
                    "mcp_demo_search",
                    &call,
                    &preview,
                    crate::tools::BUILTIN_TOOL_NAMES,
                )
                .map_err(|e| e.to_string())?,
                preview
            );
        }
        assert_eq!(output.as_str(), full);
    }

    let workspace_entries: Vec<_> = std::fs::read_dir(&workspace)
        .map_err(|e| e.to_string())?
        .flatten()
        .collect();
    assert!(workspace_entries.is_empty());
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&artifact_root);
    Ok(())
}

fn preview_artifact_id(preview: &str) -> Result<grapt_types::ArtifactId, String> {
    let art_start = preview
        .find("\"artifact\":\"")
        .ok_or("preview missing artifact pointer")?
        + "\"artifact\":\"".len();
    let art_end = preview[art_start..]
        .find('"')
        .ok_or("unterminated artifact id")?
        + art_start;
    grapt_types::ArtifactId::new(&preview[art_start..art_end]).ok_or_else(|| "own art".to_owned())
}

async fn commit_second_shell_call(
    fixture: &Fixture,
    call_id: &str,
    bytes: &[u8],
) -> Result<grapt_types::ArtifactId, String> {
    let call = ToolCallId::new(call_id).ok_or("other call")?;
    let captured = fixture
        .artifacts()?
        .capture(
            Cursor::new(bytes),
            CaptureBound::new(64 * 1024, 4096).ok_or("bound")?,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )
        .map_err(|e| e.to_string())?;
    let mut owner = super::sustained_defects::step_owner(fixture, 2).await?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: call.clone(),
                tool: "shell".to_owned(),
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
                output: Some(
                    ToolTerminalArtifact::new(captured.reference().clone(), captured.disposition())
                        .ok_or("other terminal art")?,
                ),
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
    Ok(captured.reference().id().clone())
}

#[tokio::test]
async fn history_artifact_paginates_and_verifies_call_match() -> Result<(), String> {
    let fixture = Fixture::new("history-artifact-page")?;
    let payload = format!(
        "ALPHA_{}_OMEGA\nCommand exited with code 0.",
        "b".repeat(40_000)
    );
    fixture
        .record_exchange_call(
            (true, false, false),
            "shell",
            "shell",
            payload.as_bytes(),
            r#"{"command":"echo big"}"#,
        )
        .await?
        .ok_or("missing output")?;
    let items = fixture
        .continuation(fixture.input.clone())?
        .request_input("use the tool", true)?;
    let preview = items
        .iter()
        .find_map(|item| match item {
            CodexInputItem::ToolOutput { output, .. } => Some(output.as_str().to_owned()),
            _ => None,
        })
        .ok_or("missing shell preview")?;
    let own_art = preview_artifact_id(&preview)?;
    let own_call = ToolCallId::new("call_d2a_read").ok_or("own call")?;

    let mut recovered = String::new();
    let mut offset = 0u64;
    let mut pages = 0usize;
    loop {
        let raw = writer_history_artifact(
            fixture.inbox()?,
            fixture.artifacts()?,
            &fixture.session,
            None,
            Some(&own_art),
            Some(offset),
            Some(16 * 1024),
        )?;
        let page: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        assert_eq!(page["artifact"], own_art.as_str());
        assert_eq!(page["call"], own_call.as_str());
        recovered.push_str(page["content"].as_str().ok_or("content")?);
        pages += 1;
        match page["nextOffset"].as_u64() {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert!(pages >= 3);
    assert_eq!(recovered, payload);

    assert!(writer_history_artifact(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        Some(&own_call),
        Some(&own_art),
        Some(0),
        Some(64),
    )
    .is_ok());

    let other_art =
        commit_second_shell_call(&fixture, "call_other_in_session", b"SECOND_CALL_SECRET").await?;
    assert!(writer_history_artifact(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        Some(&own_call),
        Some(&other_art),
        Some(0),
        Some(64),
    )
    .is_err());
    Ok(())
}

pub(in crate::continuation) async fn commit_session_shell_call(
    fixture: &Fixture,
    session: &SessionId,
    step: u32,
    call_id: &str,
    bytes: &[u8],
) -> Result<grapt_types::ArtifactId, String> {
    let call = ToolCallId::new(call_id).ok_or("call")?;
    let captured = fixture
        .artifacts()?
        .capture(
            Cursor::new(bytes),
            CaptureBound::new(64 * 1024, 4096).ok_or("bound")?,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )
        .map_err(|e| e.to_string())?;
    let mut owner = DurableAttemptOwner::elect_owned(
        fixture.inbox()?.clone(),
        open_artifacts(&fixture.artifact_root)?,
        Arc::new(FixedClock),
        Arc::new(CountingIds(AtomicU64::new(50_000 + u64::from(step) * 100))),
        NoLiveSubscribers,
        session.clone(),
        StepNumber::new(step).ok_or("step")?,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;
    owner
        .commit(DurableFact::AttemptStarted {
            attempt: PhysicalAttemptId::new(format!("pat_{call_id}")).ok_or("pat")?,
        })
        .await
        .map_err(|e| e.to_string())?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: call.clone(),
                tool: "shell".to_owned(),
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
                output: Some(
                    ToolTerminalArtifact::new(captured.reference().clone(), captured.disposition())
                        .ok_or("terminal art")?,
                ),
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
    Ok(captured.reference().id().clone())
}

fn assert_missing_like(
    fixture: &Fixture,
    session: &SessionId,
    art: &grapt_types::ArtifactId,
    expected_template: &str,
) -> Result<(), String> {
    let err = writer_history_artifact(
        fixture.inbox()?,
        fixture.artifacts()?,
        session,
        None,
        Some(art),
        Some(0),
        Some(64),
    )
    .err()
    .ok_or("unowned artifact was served")?;
    assert_eq!(err.replace(art.as_str(), "<ID>"), expected_template);
    Ok(())
}

pub(in crate::continuation) fn create_real_session(
    fixture: &Fixture,
    ids: &Arc<CountingIds>,
    label: &str,
) -> Result<SessionId, String> {
    let ids = Arc::clone(ids);
    let label = label.to_owned();
    fixture.on_writer(move |inbox| {
        let auth = grapt_types::DeterministicAuthorities::new(&FixedClock, &*ids);
        let seed = grapt_session::SessionSeed::new(
            ProjectId::new(format!("prj_{label}")).ok_or("project")?,
            format!("/work/{label}"),
            &label,
        )
        .map_err(|e| e.to_string())?;
        let mut list = grapt_session::SessionListProjector;
        let created =
            grapt_session::create_session(inbox.store_mut(), &auth, &seed, &mut [&mut list])
                .map_err(|e| e.to_string())?;
        inbox
            .store_mut()
            .elect_writer(&AggregateId::Session(created.session.clone()))
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(created.session)
    })?
}

#[tokio::test]
async fn history_artifact_enforces_cross_session_isolation() -> Result<(), String> {
    let fixture = Fixture::new("history-artifact-cross-session")?;
    fixture.record_exchange().await?;
    let ids = Arc::new(CountingIds(AtomicU64::new(90_000)));
    let missing_art = grapt_types::ArtifactId::new("art_does_not_exist").ok_or("missing art")?;
    let missing_err = writer_history_artifact(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        None,
        Some(&missing_art),
        Some(0),
        Some(64),
    )
    .err()
    .ok_or("missing artifact was served")?;
    let expected_err = missing_err.replace(missing_art.as_str(), "<ID>");

    let foreign_session = create_real_session(&fixture, &ids, "foreign_art")?;
    let foreign_input: MessageId = "msg_foreign_input".parse().map_err(|_| "foreign input")?;
    promote_test_input(
        fixture.inbox()?,
        &foreign_session,
        &foreign_input,
        "foreign",
    )?;
    let foreign_art = commit_session_shell_call(
        &fixture,
        &foreign_session,
        1,
        "call_foreign_own",
        b"FOREIGN_SESSION_PRIVATE_DATA",
    )
    .await?;
    assert!(writer_history_artifact(
        fixture.inbox()?,
        fixture.artifacts()?,
        &foreign_session,
        None,
        Some(&foreign_art),
        Some(0),
        Some(64),
    )
    .is_ok());
    assert_missing_like(&fixture, &fixture.session, &foreign_art, &expected_err)?;
    Ok(())
}

#[tokio::test]
async fn history_artifact_enforces_fork_and_rewind_isolation() -> Result<(), String> {
    let fixture = Fixture::new("history-artifact-fork-rewind")?;
    let ids = Arc::new(CountingIds(AtomicU64::new(95_000)));
    let parent_session = create_real_session(&fixture, &ids, "parent_fr")?;
    let first_input: MessageId = "msg_parent_first".parse().map_err(|_| "first")?;
    promote_test_input(fixture.inbox()?, &parent_session, &first_input, "first")?;
    let pre_fork_art = commit_session_shell_call(
        &fixture,
        &parent_session,
        1,
        "call_pre_fork",
        b"SHARED_PRE_FORK_DATA",
    )
    .await?;

    let missing_art = grapt_types::ArtifactId::new("art_missing_fr").ok_or("missing art")?;
    let missing_err = writer_history_artifact(
        fixture.inbox()?,
        fixture.artifacts()?,
        &parent_session,
        None,
        Some(&missing_art),
        Some(0),
        Some(64),
    )
    .err()
    .ok_or("missing artifact was served")?;
    let expected_err = missing_err.replace(missing_art.as_str(), "<ID>");

    let ids_fork = Arc::clone(&ids);
    let fork_src = parent_session.clone();
    let forked_session = fixture.on_writer(move |inbox| {
        let auth = grapt_types::DeterministicAuthorities::new(&FixedClock, &*ids_fork);
        grapt_session::fork_session(
            inbox.store_mut(),
            &auth,
            &fork_src,
            &mut [&mut grapt_session::inbox::InboxProjector],
        )
        .map(|forked| forked.session)
        .map_err(|e| e.to_string())
    })??;
    assert!(writer_history_artifact(
        fixture.inbox()?,
        fixture.artifacts()?,
        &forked_session,
        None,
        Some(&pre_fork_art),
        Some(0),
        Some(64),
    )
    .is_ok());

    let post_fork_input: MessageId = "msg_post_fork".parse().map_err(|_| "post fork")?;
    promote_test_input(
        fixture.inbox()?,
        &parent_session,
        &post_fork_input,
        "after fork",
    )?;
    let post_fork_art = commit_session_shell_call(
        &fixture,
        &parent_session,
        2,
        "call_post_fork_parent",
        b"PARENT_POST_FORK_DATA",
    )
    .await?;
    assert!(writer_history_artifact(
        fixture.inbox()?,
        fixture.artifacts()?,
        &parent_session,
        None,
        Some(&post_fork_art),
        Some(0),
        Some(64),
    )
    .is_ok());
    assert_missing_like(&fixture, &forked_session, &post_fork_art, &expected_err)?;

    let rewind_session = parent_session.clone();
    fixture.on_writer(move |inbox| {
        let auth = grapt_types::DeterministicAuthorities::new(&FixedClock, &*ids);
        let selected =
            grapt_session::rewind::select(inbox.store(), &rewind_session, &post_fork_input)
                .map_err(|e| e.to_string())?;
        grapt_session::rewind::commit(
            inbox.store_mut(),
            &auth,
            &selected,
            &mut [&mut grapt_session::inbox::InboxProjector],
        )
        .map_err(|e| e.to_string())
    })??;
    assert_missing_like(&fixture, &parent_session, &post_fork_art, &expected_err)?;
    Ok(())
}
