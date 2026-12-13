//! End-to-end loopback tests for Stop quality-gate continuation, stop_hook_active guard,
//! steer interaction after Stop continuation, and compiled-binary async hooks.
use super::*;

fn configure_blocking_stop(
    root: &Path,
    reason: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let stop_script = root.join("stop_gate.py");
    fs::write(
        &stop_script,
        r#"import json, sys
v = json.load(sys.stdin)
with open(sys.argv[1], 'a', encoding='utf-8') as f:
    f.write(json.dumps(v) + '\n')
print(json.dumps({'decision': 'block', 'reason': sys.argv[2]}))
"#,
    )?;
    let notify_script = root.join("notify_log.py");
    fs::write(
        &notify_script,
        r#"import json, sys
v = json.load(sys.stdin)
with open(sys.argv[1], 'a', encoding='utf-8') as f:
    f.write(json.dumps(v) + '\n')
"#,
    )?;
    let log = root.join("stop-events.jsonl");
    let profile = root.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&profile)?)?;
    config["hook_commands"] = value!({
        "stop_gate": {
            "command": [python()?, "-I", stop_script, log, reason],
            "timeout_ms": 10_000
        },
        "notify_log": {
            "command": [python()?, "-I", notify_script, log],
            "timeout_ms": 10_000
        }
    });
    config["hooks"] = value!({
        "Stop": ["stop_gate"],
        "Notification": ["notify_log"]
    });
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

fn events_by_name<'a>(events: &'a [Value], name: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|row| row["hook_event_name"] == name)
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
    let stop_events = events_by_name(&events, "Stop");
    let notify_events = events_by_name(&events, "Notification");
    assert_eq!(
        stop_events.len(),
        2,
        "expected exactly 2 Stop hook runs: {events:?}"
    );
    assert_eq!(stop_events[0]["stop_hook_active"], false);
    assert_eq!(stop_events[1]["stop_hook_active"], true);
    assert_eq!(
        notify_events.len(),
        1,
        "expected Notification to fire once after second Stop block: {events:?}"
    );
    assert_eq!(
        events.last().map(|row| &row["hook_event_name"]),
        Some(&value!("Notification")),
        "expected Notification after second Stop block: {events:?}"
    );

    let transcript = json(
        address,
        "GET",
        &format!("/api/session/{session}/message"),
        "",
    )
    .to_string();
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
    let stop_events = events_by_name(&events, "Stop");
    let notify_events = events_by_name(&events, "Notification");
    assert_eq!(
        stop_events.len(),
        1,
        "interrupted turn must run Stop exactly once: {events:?}"
    );
    assert_eq!(
        stop_events[0]["stop_hook_active"], false,
        "interrupted turn must never enter stop_hook_active=true: {events:?}"
    );
    assert_eq!(
        notify_events.len(),
        1,
        "interrupted turn must still run Notification: {events:?}"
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
    let stop_events = events_by_name(&events, "Stop");
    let notify_events = events_by_name(&events, "Notification");
    assert_eq!(
        stop_events.len(),
        1,
        "budget-exhausted turn must run Stop exactly once: {events:?}"
    );
    assert_eq!(
        stop_events[0]["stop_hook_active"], false,
        "budget-exhausted turn must never enter stop_hook_active=true: {events:?}"
    );
    assert_eq!(
        notify_events.len(),
        1,
        "budget-exhausted turn must still run Notification: {events:?}"
    );
    child.stop_after_witness(&root);
    Ok(())
}

#[test]
fn stop_hook_continuation_followed_by_human_steer_completes_plain_text_chain(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("lifecycle-stop-steer");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 240_000);
    let log = configure_blocking_stop(&root, "Double-check plain-text answer")?;
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let step1_frames = [
        value!({"type": "response.output_text.delta", "delta": "plain first answer"}),
        value!({"type": "response.output_text.done"}),
        value!({"type": "response.completed", "response": {}}),
    ];
    let step1_body: String = step1_frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();
    let provider = ProviderFixture::start(vec![
        Script::HeldRaw {
            body: step1_body,
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
        Script::SuccessText("handled human steer after stop continuation"),
        Script::SuccessText("verified steered answer"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let _ = json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_stop_plain","text":"answer directly","delivery":"queue","resume":true}"#,
    );
    entered.wait();
    let steer = json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_stop_steer","text":"follow-up steer direction","delivery":"steer","resume":true}"#,
    );
    assert!(steer.to_string().contains("msg_stop_steer"), "{steer}");
    release.wait();
    permission_residuals::wait_session_idle(address, &session);

    let bodies = locked(&provider.bodies).clone();
    assert_eq!(
        bodies.len(),
        3,
        "expected plain step 1 + promoted steer step 2 + steered stop continuation step 3, got {}",
        bodies.len()
    );
    assert!(
        bodies[1].contains("follow-up steer direction"),
        "step 2 request missing promoted steer: {}",
        bodies[1]
    );
    let transcript = json(
        address,
        "GET",
        &format!("/api/session/{session}/message"),
        "",
    )
    .to_string();
    assert!(
        transcript.contains("handled human steer after stop continuation"),
        "steered step 2 answer missing from transcript: {transcript}"
    );
    assert!(
        transcript.contains("verified steered answer"),
        "steered continuation answer missing from transcript: {transcript}"
    );
    assert!(
        !transcript.contains("no complete durable tool exchange"),
        "steered step after Stop continuation failed tool-exchange check: {transcript}"
    );
    let events = read_jsonl(&log)?;
    let stop_events = events_by_name(&events, "Stop");
    let notify_events = events_by_name(&events, "Notification");
    assert_eq!(
        stop_events.len(),
        3,
        "expected Stop after step 1, step 2 (fresh steer budget), and step 3: {events:?}"
    );
    assert_eq!(stop_events[0]["stop_hook_active"], false);
    assert_eq!(stop_events[1]["stop_hook_active"], false);
    assert_eq!(stop_events[2]["stop_hook_active"], true);
    assert_eq!(notify_events.len(), 1, "{events:?}");
    child.stop_after_witness(&root);
    Ok(())
}

fn configure_async_post_tool(
    root: &Path,
) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let gate = root.join("release-async.gate");
    let marker = root.join("async-post-tool.marker");
    let script = root.join("async_post_tool.py");
    fs::write(
        &script,
        r#"import json, os, sys, time
_ = json.load(sys.stdin)
gate, marker = sys.argv[1], sys.argv[2]
deadline = time.monotonic() + 10.0
while not os.path.exists(gate) and time.monotonic() < deadline:
    time.sleep(0.05)
with open(marker, 'w', encoding='utf-8') as f:
    f.write('async-done')
print(json.dumps({
    'hookSpecificOutput': {
        'additionalContext': 'headless async post-tool completed'
    }
}))
"#,
    )?;
    let profile = root.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&profile)?)?;
    config["hook_commands"] = value!({
        "async_post": {
            "command": [python()?, "-I", script, gate, marker],
            "timeout_ms": 15_000,
            "async": true
        }
    });
    config["hooks"] = value!({"PostToolUse": ["async_post"]});
    fs::write(profile, serde_json::to_vec(&config)?)?;
    Ok((gate, marker))
}

#[test]
fn async_post_tool_use_hook_runs_non_blocking_and_records_durable_notice(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("lifecycle-async-post-tool");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 240_000);
    let (gate, marker) = configure_async_post_tool(&root)?;

    let workspace = super::root("lifecycle-async-post-tool-ws");
    process_fixture::cleanup(&workspace);
    let _ws_cleanup = terminal_coordination::RootCleanup(workspace.clone());
    fs::create_dir_all(&workspace)?;
    fs::write(workspace.join("source.txt"), "original")?;

    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_async_edit",
            tool: "edit",
            arguments: value!({"path": "source.txt", "old_text": "original", "new_text": "changed"}),
        },
        Script::SuccessText("turn finished before async hook"),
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
        r#"{"id":"msg_async_post","text":"edit source.txt","delivery":"queue","resume":true}"#,
    );
    assert!(
        response.to_string().contains("msg_async_post"),
        "{response}"
    );
    // Turn must complete while the async PostToolUse hook is still gated.
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(fs::read_to_string(workspace.join("source.txt"))?, "changed");
    assert!(
        !marker.exists(),
        "async PostToolUse hook should still be waiting on gate when turn finished"
    );

    // Release the async hook and wait for both its marker file and durable notice.
    fs::write(&gate, "go")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let transcript = json(
            address,
            "GET",
            &format!("/api/session/{session}/message"),
            "",
        )
        .to_string();
        if marker.exists()
            && transcript.contains("lifecycleHook")
            && transcript.contains("headless async post-tool completed")
            && transcript.contains(r#"\"async\":true"#)
        {
            assert_eq!(fs::read_to_string(&marker)?, "async-done");
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "async PostToolUse hook did not record marker + durable notice in time: marker={}, transcript={transcript}",
                marker.exists()
            )
            .into());
        }
        thread::sleep(Duration::from_millis(50));
    }
    child.stop_after_witness(&root);
    Ok(())
}

/// Interrupting a Session stops the async hook its last turn left running:
/// released afterwards, the hook never finishes, and the transcript says why.
#[test]
fn interrupting_a_session_stops_its_running_async_hook() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("lifecycle-async-interrupt");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 240_000);
    let (gate, marker) = configure_async_post_tool(&root)?;
    let workspace = super::root("lifecycle-async-interrupt-ws");
    process_fixture::cleanup(&workspace);
    let _ws_cleanup = terminal_coordination::RootCleanup(workspace.clone());
    fs::create_dir_all(&workspace)?;
    fs::write(workspace.join("source.txt"), "original")?;
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_async_interrupt",
            tool: "edit",
            arguments: value!({"path": "source.txt", "old_text": "original", "new_text": "changed"}),
        },
        Script::SuccessText("turn finished before async hook"),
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
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_async_interrupt","text":"edit source.txt","delivery":"queue","resume":true}"#,
    );
    permission_residuals::wait_session_idle(address, &session);
    assert!(
        !marker.exists(),
        "the async hook finished before the interrupt"
    );

    let stop = format!("/api/session/{session}/interrupt");
    // A refused stale-execution interrupt leaves the Session's hooks alone.
    let stale = request(address, "POST", &stop, r#"{"executionID":"exe_stale"}"#).0;
    assert_eq!(stale, 400, "a stale execution identity was accepted");
    thread::sleep(Duration::from_secs(1));
    let transcript = json(
        address,
        "GET",
        &format!("/api/session/{session}/message"),
        "",
    );
    assert!(
        !transcript.to_string().contains("cancelled by an interrupt"),
        "a refused interrupt cancelled the async hook: {transcript}"
    );
    assert_eq!(request(address, "POST", &stop, "{}").0, 204);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let transcript = json(
            address,
            "GET",
            &format!("/api/session/{session}/message"),
            "",
        )
        .to_string();
        if transcript.contains("cancelled by an interrupt or Session deletion") {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("the interrupt left the async hook running: {transcript}").into());
        }
        thread::sleep(Duration::from_millis(50));
    }
    // Released now, a hook still running would write its marker at once.
    fs::write(&gate, "go")?;
    thread::sleep(Duration::from_secs(1));
    assert!(
        !marker.exists(),
        "the interrupted async hook ran to completion"
    );
    child.stop_after_witness(&root);
    Ok(())
}
