//! Real native requests retain an immutable prefix across a project instruction edit.
use super::*;

#[test]
fn native_instruction_edits_use_supported_system_updates_without_relabeling_user_data(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    for (label, model, inline) in [
        ("native", "claude-opus-5-5", true),
        ("legacy", "claude-sonnet-5", false),
    ] {
        let root = root(&format!("anthropic-epochs-{label}"));
        prepare_epoch_root(&root, model)?;
        let provider = ProviderFixture::start(vec![
            Script::Raw(context_quality::anthropic_stream(
                &[
                    serde_json::json!({"type":"thinking","thinking":"inspect before editing",
                    "signature":"NATIVE-EPOCH-SIGNATURE"}),
                    serde_json::json!({"type":"tool_use","id":"toolu_epoch","name":"Write",
                    "input":{"file_path":"a.txt","content":"updated file contents"}}),
                ],
                "tool_use",
                serde_json::json!({"input_tokens":20}),
            )),
            context_quality::anthropic_text("done", serde_json::json!({"input_tokens":30})),
        ]);
        let mut child = spawn(&root, provider.address);
        let address = await_ready(&root, &mut child);
        let _approver = approval::Attachment::open(address, "*");
        let session = create(address);
        let (status, _) = request(
            address,
            "POST",
            &format!("/api/session/{session}/model"),
            &serde_json::json!({"model":{"providerID":"anthropic","id":model}}).to_string(),
        );
        assert_eq!(status, 204);
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            r#"{"id":"msg_epoch","text":"update a.txt","delivery":"queue","resume":true}"#,
        );
        wait_calls(&provider.calls, 1);
        assert!(
            write_asked(address, &session),
            "the instruction edit must occur while the write awaits approval"
        );
        fs::write(
            root.join("AGENTS.md"),
            "NATIVE-EPOCH-NEW repository policy.",
        )?;
        compaction_continuity::approve(address, &session, "toolu_epoch");
        permission_residuals::wait_session_idle(address, &session);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        let bodies = locked(&provider.bodies)
            .iter()
            .map(|body| serde_json::from_str::<serde_json::Value>(body))
            .collect::<Result<Vec<_>, _>>()?;
        assert!(bodies[0]["system"].to_string().contains("NATIVE-EPOCH-OLD"));
        assert!(bodies[1]["messages"]
            .as_array()
            .ok_or("messages")?
            .iter()
            .filter(|message| message["role"] == "assistant")
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .any(|block| block["type"] == "thinking"
                && block["thinking"] == "inspect before editing"
                && block["signature"] == "NATIVE-EPOCH-SIGNATURE"));
        if inline {
            assert_inline_system_update(&bodies)?;
        } else {
            assert_replaced_system_prompt(&bodies)?;
        }
        child.stop_after_witness(&root);
        drop(child);
        process_fixture::cleanup(&root);
    }
    Ok(())
}

/// The project policy changes while a GPT turn's tool call is open, then the
/// Session moves to native Claude and back. Claude takes the edit after a
/// complete user turn and can still control work the GPT turn could start.
#[test]
fn a_session_moves_into_and_out_of_claude_after_a_midturn_instruction_edit(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("anthropic-epochs-switch");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare_epoch_root(&root, "claude-opus-5-5")?;
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "toolu_epoch",
            tool: "write",
            arguments: serde_json::json!({"path":"a.txt","content":"updated"}),
        },
        Script::Success,
        Script::Raw(context_quality::anthropic_stream(
            &[
                serde_json::json!({"type":"tool_use","id":"toolu_list","name":"list_agents","input":{}}),
            ],
            "tool_use",
            serde_json::json!({"input_tokens":20}),
        )),
        context_quality::anthropic_text("done", serde_json::json!({"input_tokens":30})),
        Script::Success,
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let _approver = approval::Attachment::open(address, "*");
    let session = create(address);
    let post = |path: &str, body: serde_json::Value| {
        let path = format!("/api/session/{session}/{path}");
        request(address, "POST", &path, &body.to_string()).0
    };
    for (index, (vendor, model)) in [
        ("openai", "gpt-live"),
        ("anthropic", "claude-opus-5-5"),
        ("openai", "gpt-live"),
    ]
    .into_iter()
    .enumerate()
    {
        let model = serde_json::json!({"model":{"providerID":vendor,"id":model}});
        assert_eq!(post("model", model), 204);
        let id = format!("msg_epoch_switch_{index}");
        post("prompt", serde_json::json!({"id":id,"text":"continue"}));
        if index == 0 {
            assert!(write_asked(address, &session), "the write never asked");
            fs::write(root.join("AGENTS.md"), "NATIVE-EPOCH-NEW policy.")?;
            compaction_continuity::approve(address, &session, "toolu_epoch");
        }
        manual_compaction::assert_carried(&root, &id, "session.execution.succeeded.1");
        permission_residuals::wait_session_idle(address, &session);
        assert_eq!(post("preset", serde_json::json!({"preset":"bypass"})), 204);
    }
    let bodies = locked(&provider.bodies)
        .iter()
        .map(|body| serde_json::from_str::<serde_json::Value>(body))
        .collect::<Result<Vec<_>, _>>()?;
    child.stop_after_witness(&root);
    assert_eq!(bodies.len(), 5);
    let messages = bodies[2]["messages"].as_array().ok_or("messages")?;
    let edit = messages
        .iter()
        .position(|message| {
            message["role"] == "system" && message.to_string().contains("NATIVE-EPOCH-NEW")
        })
        .ok_or_else(|| format!("no system update: {messages:?}"))?;
    assert_eq!(messages[edit - 1]["role"], "user");
    assert!(messages[edit - 1].to_string().contains("invoked `write`"));
    assert_eq!(messages[edit + 1]["role"], "assistant");
    let tools = bodies[2]["tools"].as_array().ok_or("tools")?;
    for (name, offered) in [
        ("Bash", cfg!(unix)),
        ("write_stdin", true),
        ("wait_agent", true),
        ("exec_command", false),
        ("spawn_agent", false),
    ] {
        assert_eq!(
            tools.iter().any(|tool| tool["name"] == name),
            offered,
            "{name}"
        );
    }
    let listed = bodies[3]["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .ok_or("tool result")?;
    assert_eq!(listed["content"][0]["is_error"], false, "{listed}");
    assert!(bodies[4]["input"].to_string().contains("under anthropic@1"));
    Ok(())
}

/// An attended Anthropic root serving `model`, with the old project policy
/// and a file for the model to rewrite.
pub(super) fn prepare_epoch_root(
    root: &Path,
    model: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    prepare(root, 120_000);
    attended(root);
    context_quality::configure_anthropic(root, 200_000);
    for name in ["model-catalog.json", "anthropic-account-models.json"] {
        let path = root.join(name);
        fs::write(
            &path,
            fs::read_to_string(&path)?.replace("claude-live", model),
        )?;
    }
    fs::write(
        root.join("AGENTS.md"),
        "NATIVE-EPOCH-OLD repository policy.",
    )?;
    fs::write(root.join("a.txt"), "file contents")?;
    Ok(())
}

/// Whether the write call reaches the Session's pending permission list.
fn write_asked(address: SocketAddr, session: &str) -> bool {
    permission_residuals::wait_until(
        Duration::from_secs(10),
        permission_residuals::SETTLE_POLL,
        || {
            let page = json(
                address,
                "GET",
                &format!("/api/session/{session}/permission"),
                "",
            );
            page["data"].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|row| row["source"]["callID"] == "toolu_epoch")
            })
        },
    )
    .is_some()
}

/// A native model keeps the system prefix and carries the edit as a trailing
/// system message, never inside user data.
fn assert_inline_system_update(
    bodies: &[serde_json::Value],
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(bodies[0]["system"], bodies[1]["system"]);
    let messages = bodies[1]["messages"].as_array().ok_or("messages")?;
    let last = messages.last().ok_or("last message")?;
    assert_eq!(last["role"], "system");
    assert!(last.to_string().contains("NATIVE-EPOCH-NEW"));
    assert!(!last.to_string().contains("NATIVE-EPOCH-OLD"));
    let results = &messages.get(messages.len() - 2).ok_or("tool results")?["content"];
    assert_eq!(results[0]["type"], "tool_result");
    assert_eq!(results[0]["tool_use_id"], "toolu_epoch");
    assert!(messages
        .iter()
        .filter(|message| message["role"] == "user")
        .all(|message| !message.to_string().contains("NATIVE-EPOCH-NEW")));
    Ok(())
}

/// A model without system messages receives the edit in a replaced system prompt.
fn assert_replaced_system_prompt(
    bodies: &[serde_json::Value],
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(bodies[1]["system"].to_string().contains("NATIVE-EPOCH-NEW"));
    assert!(!bodies[1]["system"].to_string().contains("NATIVE-EPOCH-OLD"));
    assert!(bodies[1]["messages"]
        .as_array()
        .ok_or("messages")?
        .iter()
        .all(|message| message["role"] != "system"));
    Ok(())
}
