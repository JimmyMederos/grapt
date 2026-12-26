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

#[tokio::test]
async fn history_artifact_refuses_foreign_and_missing_without_leak() -> Result<(), String> {
    let fixture = Fixture::new("history-artifact-foreign")?;
    fixture.record_exchange().await?;
    let foreign_captured = fixture
        .artifacts()?
        .capture(
            Cursor::new(b"FOREIGN_SESSION_PRIVATE_DATA"),
            CaptureBound::new(64 * 1024, 4096).ok_or("bound")?,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )
        .map_err(|e| e.to_string())?;
    let foreign_art = foreign_captured.reference().id().clone();
    let foreign_err = writer_history_artifact(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        None,
        Some(&foreign_art),
        Some(0),
        Some(64),
    )
    .err()
    .ok_or("foreign artifact was served")?;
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
    assert!(foreign_err.contains("no settled artifact"));
    assert!(missing_err.contains("no settled artifact"));
    assert!(!foreign_err.contains("FOREIGN_SESSION_PRIVATE_DATA"));
    Ok(())
}
