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
pub(super) fn output_of(body: &str, call: &str) -> Result<String, Box<dyn std::error::Error>> {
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

#[test]
fn user_lens_refusals_reach_the_model_and_public_history() -> Result<(), Box<dyn std::error::Error>>
{
    let _journey = process_journey_custody();
    let base = root("lens-errors");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    let root = &layout.service;
    let config = root.join("grapt.jsonc");
    let mut settings: serde_json::Value = serde_json::from_slice(&fs::read(&config)?)?;
    settings["tool_lens"] = "anthropic".into();
    fs::write(&config, settings.to_string())?;
    fs::write(
        layout.workspace.join("grapt.jsonc"),
        r#"{"tool_lens":"off","context_compiler":false}"#,
    )?;
    fs::write(
        layout.workspace.join("locked.pdf"),
        include_bytes!("../../../grapt-tools/tests/fixtures/pdf/locked.pdf"),
    )?;
    fs::write(layout.workspace.join("anchor.txt"), "unchanged")?;
    let call = |id, tool, args| Script::Raw(skill_activation::tool_call(id, tool, args));
    let provider = ProviderFixture::start(vec![
        call("call_bad_read", "Read", serde_json::json!({})),
        call(
            "call_bad_edit",
            "Edit",
            serde_json::json!({"file_path":"anchor.txt","new_string":"new"}),
        ),
        call(
            "call_pdf",
            "read_pdf",
            serde_json::json!({"path":"locked.pdf","pages":"1"}),
        ),
        call(
            "call_anchor",
            "Edit",
            serde_json::json!({"file_path":"anchor.txt","old_string":"missing","new_string":"new"}),
        ),
        call("call_typo", "Readd", serde_json::json!({})),
        Script::Success,
        Script::Success,
        Script::Success,
    ]);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(root, &mut child);
    let session = create(address);
    assert_eq!(
        request(
            address,
            "POST",
            &format!("/api/session/{session}/preset"),
            r#"{"preset":"bypass"}"#
        )
        .0,
        204
    );
    let prompt = |session: &str, id: &str| {
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            &serde_json::json!({"id":id, "text":"inspect","delivery":"queue","resume":true})
                .to_string(),
        );
        permission_residuals::wait_session_idle(address, session);
    };
    prompt(&session, "msg_errors");
    for (id, needle) in [
        ("call_bad_read", "Correct the arguments for Read"),
        ("call_bad_edit", "missing required parameter `old_string`"),
        ("call_pdf", "encrypted PDF; provide an unencrypted copy"),
        ("call_anchor", "reread the file"),
        ("call_typo", "did you mean"),
    ] {
        let state = transcript_state(address, &session, id)?;
        let message = state["error"]["message"]
            .as_str()
            .ok_or("failure message")?;
        assert!(message.contains(needle), "{id}: {message}");
    }
    settings["tool_lens"] = "off".into();
    fs::write(config, settings.to_string())?;
    prompt(&session, "msg_pinned");
    prompt(&create(address), "msg_fresh");
    child.stop_after_witness(root);
    let bodies = locked(&provider.bodies);
    assert_eq!(bodies.len(), 8);
    let anchor = output_of(&bodies[4], "call_anchor")?;
    assert!(
        anchor.contains("Edit old_string not found") && !anchor.contains("old_text"),
        "{anchor}"
    );
    assert!(bodies[6].contains(r#""name":"Read""#));
    assert!(bodies[7].contains(r#""name":"read""#));
    Ok(())
}

#[test]
fn explicit_auto_overrides_host_lens_and_still_validates_the_user_file(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let base = root("lens-cli");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    let provider = ProviderFixture::start(vec![Script::Success]);
    let installed = process_fixture::installed_product_binary();
    let run = || {
        process_fixture::embedded_run(&layout, provider.address, installed.path())
            .args(["--ephemeral", "--tool-lens", "auto", "hello"])
            .env("GRAPT_TOOL_LENS", "anthropic")
            .output()
    };
    let config = layout.service.join("grapt.jsonc");
    let mut settings: serde_json::Value = serde_json::from_slice(&fs::read(&config)?)?;
    settings["tool_lens"] = "google".into();
    fs::write(&config, settings.to_string())?;
    let result = run()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains(r#""name":"read""#));
    settings["tool_lens"] = "typo".into();
    fs::write(config, settings.to_string())?;
    let rejected = run()?;
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        !rejected.status.success() && error.contains("tool_lens") && error.contains("grapt.jsonc"),
        "{error}"
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn malformed_ambient_settings_are_rejected_before_cli_overrides(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let base = root("invalid-ambient");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    let provider = ProviderFixture::start(vec![Script::Success]);
    let installed = process_fixture::installed_product_binary();
    for (ephemeral, variable, flag, value, spelling) in [
        (
            true,
            "GRAPT_TOOL_LENS",
            "--tool-lens",
            "auto",
            "openai-shell",
        ),
        (
            true,
            "GRAPT_CONTEXT_COMPILER",
            "--context-compiler",
            "off",
            "baseline",
        ),
        (
            false,
            "GRAPT_CONTEXT_COMPILER",
            "--context-compiler",
            "on",
            "baseline",
        ),
    ] {
        let mut run = process_fixture::embedded_run(&layout, provider.address, installed.path());
        if ephemeral {
            run.arg("--ephemeral");
        }
        let result = run
            .args([flag, value, "hello"])
            .env(variable, "PRIVATE-invalid")
            .output()?;
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success()
                && error.contains(variable)
                && error.contains(spelling)
                && !error.contains("PRIVATE-invalid"),
            "{error}"
        );
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn prepared_read_and_approved_edit_keep_lens_diagnostics() -> Result<(), Box<dyn std::error::Error>>
{
    let _journey = process_journey_custody();
    let base = root("approved-edit");
    let _cleanup = terminal_coordination::RootCleanup(base.clone());
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    let global = layout.service.join("global-config");
    fs::create_dir_all(&global)?;
    fs::write(
        global.join("grapt.json"),
        r#"{"permission":{"edit":"ask"}}"#,
    )?;
    fs::write(layout.workspace.join("anchor.txt"), "unchanged")?;
    let provider = ProviderFixture::start(vec![
        Script::Raw(skill_activation::tool_call(
            "call_invalid_offset",
            "Read",
            serde_json::json!({"file_path":"anchor.txt", "offset":0}),
        )),
        Script::Raw(skill_activation::tool_call(
            "call_approved_edit",
            "Edit",
            serde_json::json!({"file_path":"anchor.txt","old_string":"missing","new_string":"new"}),
        )),
        Script::Success,
    ]);
    let mut child =
        layout.spawn_controlled_with(provider.address, &[("GRAPT_TOOL_LENS", "anthropic")]);
    let address = await_ready(&layout.service, &mut child);
    let _approver = approval::Attachment::open(address, "*");
    let session = create(address);
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_approved_edit","text":"inspect","delivery":"queue","resume":true}"#,
    );
    let ask = write_overwrite::asked(address, &session, "call_approved_edit");
    assert_eq!(ask["action"], "fs.modify");
    write_overwrite::reply(address, &session, &ask, "once");
    permission_residuals::wait_session_idle(address, &session);
    for (id, expected) in [
        ("call_invalid_offset", "Correct the arguments for Read"),
        ("call_approved_edit", "reread the file"),
    ] {
        let state = transcript_state(address, &session, id)?;
        let message = state["error"]["message"]
            .as_str()
            .ok_or("missing failure")?;
        assert!(message.contains(expected), "{id}: {message}");
    }
    child.stop_after_witness(&layout.service);
    Ok(())
}
