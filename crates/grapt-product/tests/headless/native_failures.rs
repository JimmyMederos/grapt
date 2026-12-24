//! Census regressions reach both the next model call and public transcript.
use super::*;

#[test]
fn native_failure_causes_reach_model_and_transcript_without_stderr_credentials(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let base = root("native-failure-causes");
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 30_000);
    let root = layout.service.as_path();
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    unattended(root);
    fs::write(layout.workspace.join("binary.rs"), b"binary\0data")?;
    let command = if cfg!(windows) {
        "echo FIRST-LINE & echo NATIVE_STDERR 1>&2 & echo api_key=PRIVATE_STDERR_KEY 1>&2 & ping -n 60 127.0.0.1 >nul"
    } else {
        "echo FIRST-LINE; printf 'NATIVE_STDERR\\napi_key=PRIVATE_STDERR_KEY\\n' >&2; sleep 60"
    };
    let provider = ProviderFixture::start(vec![
        Script::Raw(skill_activation::tool_call(
            "call_native_timeout",
            "shell",
            serde_json::json!({"command":command,"timeout_ms":1000}),
        )),
        Script::Raw(skill_activation::tool_call(
            "call_native_exec",
            "exec_command",
            serde_json::json!({"cmd":"echo witness","shell":"relative/sh"}),
        )),
        Script::Raw(skill_activation::tool_call(
            "call_native_read",
            "read",
            serde_json::json!({"path":"binary.rs","offset":1,"limit":60}),
        )),
        Script::Raw(skill_activation::tool_call(
            "call_native_grep",
            "grep",
            serde_json::json!({"pattern":"[","regex":true}),
        )),
        Script::Success,
    ]);
    let mut service = layout.spawn(provider.address);
    let address = await_ready(root, &mut service);
    let session = create(address);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_native_causes","text":"inspect tool failures","delivery":"queue","resume":true}"#,
    );
    for call in ["call_native_timeout", "call_native_read"] {
        compaction_continuity::approve(address, &session, call);
    }
    polling::wait_calls(&provider.calls, 5);
    // The command that outlasted its call is still running: stop it.
    session_stop::stop(address, &session, "{}");
    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 5);
    let initial: serde_json::Value = serde_json::from_str(&bodies[0])?;
    let description = initial["tools"]
        .as_array()
        .ok_or("provider tools missing")?
        .iter()
        .find(|tool| tool["name"] == "exec_command")
        .and_then(|tool| tool["description"].as_str())
        .ok_or("exec shell guidance missing")?;
    assert!(description.contains("Available shells: "), "{description}");
    assert!(description.len() <= 512, "{description}");
    assert_native_failure_evidence(address, session, bodies)?;
    service.stop_after_witness(root);
    Ok(())
}

fn assert_native_failure_evidence(
    address: SocketAddr,
    session: String,
    bodies: Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let running = output_of(&bodies[1], "call_native_timeout")?;
    let transcript = transcript_state(address, &session, "call_native_timeout")?;
    assert_eq!(transcript["status"], "completed", "{transcript}");
    let transcript = transcript["content"].to_string();
    for shown in [&running, &transcript] {
        assert!(shown.contains("still running after 1000 ms"), "{shown}");
        assert!(shown.contains("FIRST-LINE"), "{shown}");
        assert!(shown.contains("NATIVE_STDERR"), "{shown}");
        assert!(!shown.contains("PRIVATE_STDERR_KEY"), "{shown}");
    }
    for (index, call, tool, cause) in [
        (
            2,
            "call_native_exec",
            "exec_command",
            "use a supported shell name or an absolute path",
        ),
        (3, "call_native_read", "read", "marks it binary"),
        (
            4,
            "call_native_grep",
            "grep",
            "tool preparation failed: grep regex is invalid or exceeds its compile bound",
        ),
    ] {
        let output = output_of(&bodies[index], call)?;
        let failure = if tool == "grep" {
            "Tool failed: EffectFailed".to_owned()
        } else {
            format!("{tool} failed")
        };
        assert!(
            output.contains(&failure) && output.contains(cause),
            "{output}"
        );
        assert!(!output.contains("PRIVATE_STDERR_KEY"));
        if tool == "exec_command" {
            assert!(output.contains("relative/sh"), "{output}");
            assert!(output.contains("available shells: "), "{output}");
        }
        let state = transcript_state(address, &session, call)?;
        assert_eq!(state["status"], "error");
        let detail = state["error"]["message"]
            .as_str()
            .ok_or("transcript diagnostic missing")?;
        assert!(detail.contains(cause), "{detail}");
        if tool == "exec_command" {
            assert!(detail.contains("relative/sh"), "{detail}");
            assert!(detail.contains("available shells: "), "{detail}");
        }
        assert!(!detail.contains("PRIVATE_STDERR_KEY"));
        assert!(detail.len() <= 2048);
    }
    Ok(())
}

/// What the model was given for `call`.
fn output_of(body: &str, call: &str) -> Result<String, Box<dyn std::error::Error>> {
    let body: serde_json::Value = serde_json::from_str(body)?;
    let output = body["input"]
        .as_array()
        .ok_or("model input")?
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call)
        .and_then(|item| item["output"].as_str())
        .ok_or("model diagnostic missing")?;
    Ok(output.to_owned())
}

fn transcript_state(
    address: SocketAddr,
    session: &str,
    call: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let path = format!("/api/session/{session}/message?order=asc");
    let history = json(address, "GET", &path, "");
    let state = history["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .find(|part| part["type"] == "tool" && part["id"] == call)
        .map(|part| part["state"].clone())
        .ok_or("transcript tool missing")?;
    Ok(state)
}
