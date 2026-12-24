use super::*;
use crate::tools::TerminalRegistry;

/// The background recovery notice, read on `gateway`'s writer.
fn notice(
    gateway: &InboxGateway,
    artifacts: &Arc<FilesystemArtifactStore>,
    session: &SessionId,
    live: &Arc<TerminalRegistry>,
) -> Result<Option<String>, String> {
    let (artifacts, session, live) = (Arc::clone(artifacts), session.clone(), Arc::clone(live));
    super::super::test_support::on_test_writer(gateway, move |inbox| {
        super::super::background::notice(inbox.store(), &artifacts, &session, &live)
            .map_err(String::from)
    })?
}

fn report(done: bool) -> Vec<u8> {
    serde_json::json!({
        "session_id":"op_restart_command", "status":if done {"exited"} else {"running"},
        "done":done, "output":"retained output", "output_cursor":15,
        "recovery":{"started_ms":123456,"host":"local/linux/fixture-host"},
    })
    .to_string()
    .into_bytes()
}

#[tokio::test]
async fn detached_work_is_recovered_after_database_and_artifact_reopen_without_replay(
) -> Result<(), String> {
    let mut fixture = Fixture::new("background-restart")?;
    fixture
        .record_exchange_call(
            (true, false, false),
            "exec_command",
            "shell",
            &report(false),
            r#"{"cmd":"never replay this command"}"#,
        )
        .await?;
    let input = fixture.input.clone();
    fixture.close();
    let continuation = fixture.reopen(input)?;
    let live = Arc::new(TerminalRegistry::default());
    let note = notice(
        continuation.test_gateway(),
        &continuation.artifacts,
        &continuation.session,
        &live,
    )?
    .ok_or("recovery notice missing")?;
    for expected in [
        "previously started",
        "status unknown",
        "fixture-host",
        "123456",
        "last observed \"running\"",
        "history({\"call\":\"call_d2a_read\"})",
        "Never replay",
    ] {
        assert!(note.contains(expected), "missing {expected}: {note}");
    }
    assert!(
        !note.contains("never replay this command"),
        "raw command leaked into recovery"
    );
    let recovered = continuation.with_background_recovery(Some(note.clone()));
    let (items, _, opening) =
        recovered
            .share()
            .request_with_instructions("use the tool", false, &[])?;
    assert!(
        matches!(items.get(opening + 1), Some(CodexInputItem::Message(InputMessage { role: MessageRole::User, content })) if content == &note)
    );
    let foreign = "ses_recovery_foreign".parse().map_err(|_| "session")?;
    assert!(notice(
        recovered.test_gateway(),
        &recovered.artifacts,
        &foreign,
        &live
    )?
    .is_none());
    Ok(())
}

#[tokio::test]
async fn final_observations_and_server_tool_impostors_do_not_become_background_work(
) -> Result<(), String> {
    for (execution, tool, action, done) in [
        (ToolExecution::Local, "exec_command", "shell", true),
        (
            ToolExecution::ProviderHosted,
            "exec_command",
            "shell",
            false,
        ),
        (ToolExecution::Local, "read", "read", false),
        (ToolExecution::Local, "exec_command", "mcp.remote", false),
    ] {
        let fixture = Fixture::new("background-provenance")?;
        fixture
            .record_owned_exchange_call(
                (true, false, false),
                tool,
                action,
                &report(done),
                "{}",
                execution,
            )
            .await?;
        let actual = notice(
            fixture.inbox()?,
            fixture.artifacts()?,
            &fixture.session,
            &Arc::new(TerminalRegistry::default()),
        );
        if action == "mcp.remote" {
            let error = actual
                .err()
                .ok_or("contradictory permission provenance was not refused")?;
            assert!(error.contains("tool identity conflicts with its permission action"));
        } else {
            assert!(actual?.is_none());
        }
    }
    Ok(())
}

/// A command its call left running is forgotten by a restart, unless its end
/// was recorded first. The service that started it records that itself.
#[tokio::test]
async fn a_shell_command_left_running_is_recovered_until_its_end_is_recorded() -> Result<(), String>
{
    let handle = serde_json::json!({
        "status":"running", "backgrounded":true, "task_id":"op_restart_command",
        "recovery":{"started_ms":123456,"host":"local/linux/fixture-host"},
        "output":"retained output", "notice":"The command is running in the background.",
    });
    let finished = serde_json::json!({"output":"done"});
    for (label, output, recorded, expected) in [
        ("lost", &handle, false, true),
        ("recorded", &handle, true, false),
        ("finished", &finished, false, false),
    ] {
        let fixture = Fixture::new(&format!("background-shell-{label}"))?;
        let output = output.to_string().into_bytes();
        let command = r#"{"command":"never replay this command"}"#;
        fixture
            .record_exchange_call((true, false, false), "shell", "shell", &output, command)
            .await?;
        if recorded {
            let session = fixture.session.clone();
            super::super::test_support::on_test_writer(fixture.inbox()?, move |inbox| {
                let task = grapt_types::OperationId::new("op_restart_command").ok_or("task")?;
                let id = crate::background_shell::record_id(&task);
                let row = "INSERT INTO session_message (id, session_id, type, text, delivery, seq)
                    VALUES (?1, ?2, 'user', 'it ended', 'steer', 9000)";
                let tx = inbox.store_mut().governed_transaction();
                let tx = tx.map_err(|error| error.to_string())?;
                let written = tx.execute(row, [id.as_str(), session.as_str()]);
                written.map_err(|error| error.to_string())?;
                tx.commit().map_err(|error| error.to_string())?.discard();
                Ok::<_, String>(())
            })??;
        }
        let registry = Arc::new(TerminalRegistry::default());
        let note = notice(
            fixture.inbox()?,
            fixture.artifacts()?,
            &fixture.session,
            &registry,
        )?;
        assert_eq!(note.is_some(), expected, "{label}: {note:?}");
        if let Some(note) = note {
            for part in ["op_restart_command", "status unknown", "fixture-host"] {
                assert!(note.contains(part), "missing {part}: {note}");
            }
            assert!(!note.contains("never replay this command"), "{note}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn unrelated_reads_keep_recovery_and_a_later_final_poll_removes_it() -> Result<(), String> {
    let fixture = Fixture::new("background-latest")?;
    fixture
        .record_exchange_call(
            (true, false, false),
            "exec_command",
            "shell",
            &report(false),
            "{}",
        )
        .await?;
    // Source reads do not count toward the native terminal recovery window.
    super::sustained_defects::settled_step(&fixture, 2, 70, "later-read").await?;
    let registry = Arc::new(TerminalRegistry::default());
    assert!(notice(
        fixture.inbox()?,
        fixture.artifacts()?,
        &fixture.session,
        &registry
    )?
    .is_some());
    let mut owner = super::sustained_defects::step_owner(&fixture, 3).await?;
    let call = ToolCallId::new("final-poll").ok_or("call")?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: call.clone(),
                tool: "write_stdin".into(),
                input: r#"{"session_id":"op_restart_command"}"#.into(),
                execution: ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await
        .map_err(|error| error.to_string())?;
    let captured = fixture
        .artifacts()?
        .capture(
            Cursor::new(report(true)),
            CaptureBound::new(MAX_BLOCK_CAPTURE_BYTES, 64 * 1024).ok_or("bound")?,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )
        .map_err(|error| error.to_string())?;
    let output = ToolTerminalArtifact::new(captured.reference().clone(), captured.disposition())
        .ok_or("output")?;
    owner
        .commit(DurableFact::ToolTerminal {
            call,
            outcome: ToolTerminalOutcome::Completed {
                output: Some(output),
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
    assert!(
        notice(
            fixture.inbox()?,
            fixture.artifacts()?,
            &fixture.session,
            &registry
        )?
        .is_none(),
        "an older running observation resurrected a final command"
    );
    Ok(())
}

/// Record a silent `execute` parent whose nested `tool` child settles with a
/// still-running terminal report.
async fn record_silent_parent_with_nested_report(
    fixture: &Fixture,
    tool: &str,
    parent: &ToolCallId,
    call: &ToolCallId,
) -> Result<(), String> {
    let mut owner = super::sustained_defects::step_owner(fixture, 1).await?;
    owner
        .commit(DurableFact::Fragment {
            fragment: Box::new(AttemptFragment::ToolCalled {
                call: parent.clone(),
                tool: "execute".into(),
                input: "{}".into(),
                execution: ToolExecution::Local,
                state: AdapterState::none(),
            }),
        })
        .await
        .map_err(|error| error.to_string())?;
    owner
        .commit(DurableFact::NestedToolCalled {
            parent: parent.clone(),
            call: call.clone(),
            tool: grapt_types::ToolDefinitionId::new(tool).ok_or("tool")?,
            catalog: grapt_types::ToolSchemaVersion::new("catalog-recovery").ok_or("catalog")?,
            input: grapt_runtime::BoundedToolInput::new(b"{}".to_vec())
                .map_err(|error| error.to_string())?,
        })
        .await
        .map_err(|error| error.to_string())?;
    let captured = fixture
        .artifacts()?
        .capture(
            Cursor::new(report(false)),
            CaptureBound::new(MAX_BLOCK_CAPTURE_BYTES, 64 * 1024).ok_or("bound")?,
            ArtifactKind::CapturedOutput,
            Sensitivity::SecretBearing,
        )
        .map_err(|error| error.to_string())?;
    owner
        .commit(DurableFact::ToolTerminal {
            call: call.clone(),
            outcome: ToolTerminalOutcome::Completed {
                output: Some(
                    ToolTerminalArtifact::new(captured.reference().clone(), captured.disposition())
                        .ok_or("output")?,
                ),
            },
        })
        .await
        .map_err(|error| error.to_string())?;
    owner
        .commit(DurableFact::ToolTerminal {
            call: parent.clone(),
            outcome: ToolTerminalOutcome::Completed { output: None },
        })
        .await
        .map_err(|error| error.to_string())?;
    owner
        .commit(DurableFact::StepEnded {
            finish: FinishReason::ToolCalls,
        })
        .await
        .map_err(|error| error.to_string())?;
    drop(owner);
    Ok(())
}

#[tokio::test]
async fn background_nested_terminal_results_survive_a_silent_execute_parent_and_remain_owner_only(
) -> Result<(), String> {
    for tool in ["exec_command", "mcp.remote_exec"] {
        let mut fixture = Fixture::new("background-nested")?;
        promote_test_input(
            fixture.inbox()?,
            &fixture.session,
            &fixture.input,
            "use the tool",
        )?;
        let parent = ToolCallId::new("execute-parent").ok_or("parent")?;
        let call = ToolCallId::new("terminal-child").ok_or("call")?;
        record_silent_parent_with_nested_report(&fixture, tool, &parent, &call).await?;
        let input = fixture.input.clone();
        fixture.close();
        let reopened = fixture.reopen(input)?;
        let note = notice(
            reopened.test_gateway(),
            &reopened.artifacts,
            &reopened.session,
            &Arc::new(TerminalRegistry::default()),
        )?;
        let result = writer_history(
            reopened.test_gateway(),
            &reopened.artifacts,
            &reopened.session,
            Some(&call),
            None,
            None,
        );
        if tool == "exec_command" {
            assert!(
                note.is_some_and(|note| note.contains("history({\"call\":\"terminal-child\"})"))
            );
            let result: serde_json::Value =
                serde_json::from_slice(&result?).map_err(|error| error.to_string())?;
            assert_eq!(
                result["content"],
                String::from_utf8(report(false)).map_err(|error| error.to_string())?
            );
            let foreign = "ses_background_foreign".parse().map_err(|_| "session")?;
            assert!(writer_history(
                reopened.test_gateway(),
                &reopened.artifacts,
                &foreign,
                Some(&call),
                None,
                None
            )
            .is_err());
        } else {
            assert!(note.is_none());
            assert!(
                result.is_err(),
                "unrelated nested tool became a terminal recovery reader"
            );
        }
    }
    Ok(())
}
