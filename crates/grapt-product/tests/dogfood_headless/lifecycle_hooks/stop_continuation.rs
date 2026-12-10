//! End-to-end loopback tests for Stop quality-gate continuation and stop_hook_active guard.
use super::*;

fn configure_blocking_stop(
    root: &Path,
    reason: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let script = root.join("stop_gate.py");
    fs::write(
        &script,
        r#"import json, sys
v = json.load(sys.stdin)
with open(sys.argv[1], 'a', encoding='utf-8') as f:
    f.write(json.dumps(v) + '\n')
print(json.dumps({'decision': 'block', 'reason': sys.argv[2]}))
"#,
    )?;
    let log = root.join("stop-events.jsonl");
    let profile = root.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&profile)?)?;
    config["hook_commands"] = value!({
        "stop_gate": {
            "command": [python()?, "-I", script, log, reason],
            "timeout_ms": 10_000
        }
    });
    config["hooks"] = value!({"Stop": ["stop_gate"]});
    fs::write(profile, serde_json::to_vec(&config)?)?;
    Ok(log)
}

fn read_jsonl(log: &Path) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    if !log.exists() {
        return Ok(Vec::new());
    }
    fs::read_to_string(log)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

#[test]
fn stop_hook_block_triggers_one_continuation_with_stop_hook_active_and_never_loops(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("lifecycle-stop-continuation");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 240_000);
    let log = configure_blocking_stop(&root, "Verify tests before finishing")?;
    let workspace = super::root("lifecycle-stop-continuation-ws");
    process_fixture::cleanup(&workspace);
    let _ws_cleanup = terminal_coordination::RootCleanup(workspace.clone());
    fs::create_dir_all(&workspace)?;
    fs::write(workspace.join("source.txt"), "original")?;

    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_stop_edit",
            tool: "edit",
            arguments: value!({"path": "source.txt", "old_text": "original", "new_text": "changed"}),
        },
        Script::SuccessText("initial answer"),
        Script::SuccessText("verified tests after stop feedback"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = json(
        address,
        "POST",
        "/api/session",
        &value!({"location": {"directory": workspace}}).to_string(),
    )["data"]["id"]
        .as_str()
        .ok_or("session missing")?
        .to_owned();
    let response = json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_stop_gate","text":"edit source.txt","delivery":"queue","resume":true}"#,
    );
    assert!(response.to_string().contains("msg_stop_gate"), "{response}");
    permission_residuals::wait_session_idle(address, &session);

    let bodies = locked(&provider.bodies).clone();
    assert_eq!(
        bodies.len(),
        3,
        "expected tool step + initial answer + exactly 1 stop continuation, got {}",
        bodies.len()
    );
    assert!(
        bodies[2].contains("Verify tests before finishing"),
        "continuation request missing Stop hook reason: {}",
        bodies[2]
    );
    assert!(
        bodies[2].contains("Stop hook feedback"),
        "continuation request missing untrusted hook framing: {}",
        bodies[2]
    );
    assert_eq!(fs::read_to_string(workspace.join("source.txt"))?, "changed");

    let events = read_jsonl(&log)?;
    assert_eq!(
        events.len(),
        2,
        "expected exactly 2 Stop hook runs: {events:?}"
    );
    assert_eq!(events[0]["hook_event_name"], "Stop");
    assert_eq!(events[0]["stop_hook_active"], false);
    assert_eq!(events[1]["hook_event_name"], "Stop");
    assert_eq!(events[1]["stop_hook_active"], true);

    let transcript = json(
        address,
        "GET",
        &format!("/api/session/{session}/message"),
        "",
    )
    .to_string();
    assert!(
        transcript.contains("lifecycleHook"),
        "Stop hook notices missing"
    );
    assert!(
        transcript.contains("verified tests after stop feedback"),
        "continuation answer missing from transcript"
    );
    child.stop_after_witness(&root);
    Ok(())
}

#[test]
fn stop_hook_never_continues_on_user_interrupt() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("lifecycle-stop-interrupt");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 240_000);
    let log = configure_blocking_stop(&root, "Must not continue on interrupt")?;
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let delta = value!({"type": "response.output_text.delta", "delta": "partial"});
    let provider = ProviderFixture::start(vec![Script::HeldRaw {
        body: format!("data: {delta}\n\n"),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    }]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let _ = json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_stop_int","text":"work","delivery":"queue","resume":true}"#,
    );
    entered.wait();
    let (status, response) = request_with_read_timeout(
        address,
        "POST",
        &format!("/api/session/{session}/interrupt"),
        "{}",
        Duration::from_secs(15),
    );
    assert_eq!(status, 204, "{response:?}");
    release.wait();
    permission_residuals::wait_session_idle(address, &session);

    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "interrupted turn must never trigger a Stop continuation"
    );
    let events = read_jsonl(&log)?;
    assert!(
        events.iter().all(|row| row["stop_hook_active"] == false),
        "interrupted turn must never enter stop_hook_active=true: {events:?}"
    );
    child.stop_after_witness(&root);
    Ok(())
}

#[test]
fn stop_hook_never_continues_on_budget_exhaustion() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("lifecycle-stop-budget");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 240_000);
    provider_profile::configure_provider_route(&root, "openai-responses")?;
    for name in ["grapt.jsonc", "model-catalog.json", "account-models.json"] {
        let path = root.join(name);
        fs::write(
            &path,
            fs::read_to_string(&path)?.replace("gpt-live", "gpt-5.6"),
        )?;
    }
    let log = configure_blocking_stop(&root, "Must not continue on budget exhaustion")?;
    let frames = [
        value!({"type": "response.output_text.delta", "delta": "spent"}),
        value!({"type": "response.output_text.done"}),
        value!({"type": "response.completed", "response": {"usage": {
            "input_tokens": 100_000,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": 10_000,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 110_000
        }}}),
    ];
    let provider = ProviderFixture::start(vec![Script::Raw(
        frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect(),
    )]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let _ = json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_stop_budget","text":"expensive","delivery":"queue","resume":true,"maxBudgetUsd":0.0001}"#,
    );
    permission_residuals::wait_session_idle(address, &session);

    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "budget-exhausted turn must never trigger a Stop continuation"
    );
    let events = read_jsonl(&log)?;
    assert!(
        events.iter().all(|row| row["stop_hook_active"] == false),
        "budget-exhausted turn must never enter stop_hook_active=true: {events:?}"
    );
    child.stop_after_witness(&root);
    Ok(())
}
