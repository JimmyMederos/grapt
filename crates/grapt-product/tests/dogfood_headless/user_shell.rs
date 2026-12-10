//! A command a person types runs once in the Session directory without a
//! provider call, survives restart as a transcript row, and reaches the next
//! turn's real provider request.
use super::*;

fn shell(address: SocketAddr, session: &str, command: &str) -> (u16, Vec<u8>) {
    request(
        address,
        "POST",
        &format!("/api/session/{session}/shell"),
        &serde_json::json!({ "command": command }).to_string(),
    )
}

fn shell_rows(address: SocketAddr, session: &str) -> Vec<serde_json::Value> {
    json(
        address,
        "GET",
        &format!("/api/session/{session}/message"),
        "",
    )["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["type"] == "shell")
        .cloned()
        .collect()
}

#[test]
fn a_typed_command_runs_in_the_workspace_persists_and_reaches_the_next_turn() {
    let _journey = process_journey_custody();
    let base = root("user-shell");
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    unattended(&layout.service);
    fs::write(layout.workspace.join("marker.txt"), "workspace-marker")
        .unwrap_or_else(|error| panic!("marker write: {error}"));
    let provider = ProviderFixture::start(vec![Script::SuccessText("seen")]);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(&layout.service, &mut child);
    let session = create_in(address, &layout.workspace);

    let (empty, _) = shell(address, &session, "   ");
    assert_eq!(empty, 400, "a blank command must be refused");
    let (status, body) = shell(address, &session, "cat marker.txt");
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
    let (status, body) = shell(address, &session, "printf failing-output; exit 7");
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        0,
        "a typed command reached the provider"
    );

    let rows = shell_rows(address, &session);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let row = |command: &str| {
        rows.iter()
            .find(|row| row["command"] == command)
            .unwrap_or_else(|| panic!("no row for {command}: {rows:?}"))
    };
    let read = row("cat marker.txt");
    assert_eq!(read["status"], "exited");
    assert_eq!(read["exit"].as_f64(), Some(0.0));
    assert_eq!(read["output"]["output"], "workspace-marker");
    let failed = row("printf failing-output; exit 7");
    assert_eq!(failed["status"], "exited");
    assert_eq!(failed["exit"].as_f64(), Some(7.0));
    assert_eq!(failed["output"]["output"], "failing-output");

    child.stop_after_witness(&layout.service);
    drop(child);
    let mut child = layout.spawn(provider.address);
    let address = await_ready(&layout.service, &mut child);
    assert_eq!(
        shell_rows(address, &session),
        rows,
        "restart changed the rows"
    );

    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        r#"{"id":"msg_user_shell_next","text":"what did it print?","delivery":"queue","resume":true}"#,
    );
    wait_calls(&provider.calls, 1);
    permission_residuals::wait_session_idle(address, &session);
    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 1);
    for expected in [
        "$ cat marker.txt",
        "workspace-marker",
        "exit 7",
        "failing-output",
    ] {
        assert!(bodies[0].contains(expected), "next turn lacks {expected}");
    }
    let first = bodies[0].find("workspace-marker").unwrap_or(usize::MAX);
    let prompt = bodies[0].find("what did it print?").unwrap_or(0);
    assert!(first < prompt, "the command must precede the next prompt");
    child.stop_after_witness(&layout.service);
    process_fixture::cleanup(&base);
}

#[cfg(unix)]
#[test]
fn an_interrupt_stops_a_running_command_and_its_process_group() {
    let _journey = process_journey_custody();
    let base = root("user-shell-interrupt");
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    unattended(&layout.service);
    let provider = ProviderFixture::start(Vec::new());
    let mut child = layout.spawn(provider.address);
    let address = await_ready(&layout.service, &mut child);
    let session = create_in(address, &layout.workspace);
    // A sandboxed command may see its own PID namespace, so the witness is a
    // file the backgrounded child writes only if it outlives the stop.
    let started = layout.workspace.join("started");
    let survived = layout.workspace.join("survived");
    let command = "(sleep 3; echo late > survived) & echo up > started; wait";
    let running = {
        let session = session.clone();
        // This answer waits for the command, so it outlasts the usual bound.
        std::thread::spawn(move || {
            request_with_read_timeout(
                address,
                "POST",
                &format!("/api/session/{session}/shell"),
                &serde_json::json!({ "command": command }).to_string(),
                Duration::from_secs(60),
            )
        })
    };
    let wait = PollDeadline::new();
    while wait.pending() && !started.is_file() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(started.is_file(), "command never started");
    let (busy, _) = shell(address, &session, "true");
    assert_eq!(busy, 409, "a second command ran beside the first");
    let (stopped, body) = request(
        address,
        "POST",
        &format!("/api/session/{session}/interrupt"),
        "{}",
    );
    assert_eq!(stopped, 204, "{}", String::from_utf8_lossy(&body));
    let (status, body) = running
        .join()
        .unwrap_or_else(|_| panic!("shell request thread panicked"));
    assert!(status < 500, "{status}: {}", String::from_utf8_lossy(&body));
    std::thread::sleep(Duration::from_secs(5));
    assert!(
        !survived.exists(),
        "the backgrounded child outlived the interrupt"
    );
    let (status, body) = shell(address, &session, "true");
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
    child.stop_after_witness(&layout.service);
    process_fixture::cleanup(&base);
}
