//! A command a person types runs once in the Session directory without a
//! provider call, survives restart as a transcript row, and reaches the next
//! turn's real provider request. The commands are POSIX shell.
#![cfg(unix)]
use super::*;

/// The answer to one typed command. It waits for the command, so its bound is
/// longer than an ordinary request's.
fn shell(address: SocketAddr, session: &str, command: &str) -> (u16, Vec<u8>) {
    request_with_read_timeout(
        address,
        "POST",
        &format!("/api/session/{session}/shell"),
        &serde_json::json!({ "command": command }).to_string(),
        Duration::from_secs(60),
    )
}

fn shell_in_background(
    address: SocketAddr,
    session: &str,
    command: &'static str,
) -> thread::JoinHandle<(u16, Vec<u8>)> {
    let session = session.to_owned();
    thread::spawn(move || shell(address, &session, command))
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

fn row(rows: &[serde_json::Value], command: &str) -> serde_json::Value {
    rows.iter()
        .find(|row| row["command"] == command)
        .cloned()
        .unwrap_or_else(|| panic!("no row for {command}: {rows:?}"))
}

fn answered(response: &(u16, Vec<u8>)) -> String {
    format!("{} {}", response.0, String::from_utf8_lossy(&response.1))
}

const NOISY: &str = "head -c 15360 /dev/zero | tr '\\0' '\\1'; head -c 15360 /dev/zero | tr '\\0' '\\033'; printf ctl-end";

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

    assert_eq!(
        shell(address, &session, "   ").0,
        400,
        "a blank command must be refused"
    );
    for command in ["cat marker.txt", "printf failing-output; exit 7", NOISY] {
        let answer = shell(address, &session, command);
        assert_eq!(answer.0, 204, "{command}: {}", answered(&answer));
    }
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        0,
        "a typed command reached the provider"
    );

    let rows = shell_rows(address, &session);
    assert_eq!(rows.len(), 3, "{rows:?}");
    let read = row(&rows, "cat marker.txt");
    assert_eq!(
        (read["status"].as_str(), read["exit"].as_f64()),
        (Some("exited"), Some(0.0))
    );
    assert_eq!(read["output"]["output"], "workspace-marker");
    let failed = row(&rows, "printf failing-output; exit 7");
    assert_eq!(
        (failed["status"].as_str(), failed["exit"].as_f64()),
        (Some("exited"), Some(7.0))
    );
    assert_eq!(failed["output"]["output"], "failing-output");
    // Thirty KiB of control bytes escape sixfold in JSON; the row stays readable.
    let noisy = row(&rows, NOISY);
    let kept = noisy["output"]["output"].as_str().unwrap_or_default();
    assert!(
        kept.ends_with("ctl-end") && kept.contains('\u{1b}'),
        "{noisy:?}"
    );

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
        "ctl-end",
        "untrusted",
    ] {
        assert!(bodies[0].contains(expected), "next turn lacks {expected}");
    }
    let first = bodies[0].find("workspace-marker").unwrap_or(usize::MAX);
    let prompt = bodies[0].find("what did it print?").unwrap_or(0);
    assert!(first < prompt, "the command must precede the next prompt");

    // Plan mode is read-only: the command is refused, recorded as never run.
    let preset = format!("/api/session/{session}/preset");
    assert_eq!(
        request(address, "POST", &preset, r#"{"preset":"plan"}"#).0,
        204
    );
    let refused = shell(address, &session, "touch planned");
    assert_eq!(refused.0, 400, "{}", answered(&refused));
    assert!(
        !layout.workspace.join("planned").exists(),
        "plan mode ran a command"
    );
    let planned = row(&shell_rows(address, &session), "touch planned");
    assert_eq!(planned["metadata"]["outcome"], "refused", "{planned:?}");
    child.stop_after_witness(&layout.service);
    process_fixture::cleanup(&base);
}

#[test]
fn an_interrupt_reaps_a_running_command_before_it_answers_and_records_it_killed() {
    let _journey = process_journey_custody();
    let base = root("user-shell-interrupt");
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    unattended(&layout.service);
    let provider = ProviderFixture::start(Vec::new());
    let mut child = layout.spawn(provider.address);
    let address = await_ready(&layout.service, &mut child);
    let session = create_in(address, &layout.workspace);
    // A sandboxed command may see its own PID namespace, so the witness is a
    // file its backgrounded child keeps growing while it lives.
    let beat = layout.workspace.join("beat");
    let command = "(while :; do echo x >> beat; sleep 0.1; done) & wait";
    let running = shell_in_background(address, &session, command);
    let wait = PollDeadline::new();
    while wait.pending() && !beat.is_file() {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(beat.is_file(), "command never started");
    let started = shell_rows(address, &session);
    assert_eq!(
        row(&started, command)["status"],
        "running",
        "the start is recorded before it ends"
    );
    assert_eq!(
        shell(address, &session, "true").0,
        409,
        "a second command ran beside the first"
    );
    let stopped = request(
        address,
        "POST",
        &format!("/api/session/{session}/interrupt"),
        "{}",
    );
    assert_eq!(stopped.0, 204, "{}", answered(&stopped));
    // The stop answered only after the process group was reaped.
    let length = fs::metadata(&beat)
        .map(|meta| meta.len())
        .unwrap_or_default();
    thread::sleep(Duration::from_secs(1));
    assert_eq!(
        fs::metadata(&beat)
            .map(|meta| meta.len())
            .unwrap_or_default(),
        length,
        "a child outlived the stop's answer"
    );
    let answer = running
        .join()
        .unwrap_or_else(|_| panic!("shell request thread panicked"));
    assert_eq!(answer.0, 409, "{}", answered(&answer));
    assert_eq!(
        row(&shell_rows(address, &session), command)["status"],
        "killed"
    );
    assert_eq!(
        shell(address, &session, "true").0,
        204,
        "the Session stayed busy"
    );
    child.stop_after_witness(&layout.service);
    process_fixture::cleanup(&base);
}

/// Answer the one permission ask `waiting` raises with `reply`, then return
/// the command's answer.
#[track_caller]
fn answer_ask(
    address: SocketAddr,
    session: &str,
    waiting: thread::JoinHandle<(u16, Vec<u8>)>,
    reply: &str,
) -> (u16, Vec<u8>) {
    let wait = PollDeadline::new();
    let mut asked = serde_json::Value::Null;
    while wait.pending() && !waiting.is_finished() {
        asked = json(
            address,
            "GET",
            &format!("/api/session/{session}/permission"),
            "",
        );
        if let Some(id) = asked["data"][0]["id"].as_str() {
            let path = format!("/api/session/{session}/permission/{id}/reply");
            let body = serde_json::json!({ "reply": reply }).to_string();
            assert_eq!(request(address, "POST", &path, &body).0, 204);
            return waiting
                .join()
                .unwrap_or_else(|_| panic!("command thread panicked"));
        }
        thread::sleep(Duration::from_millis(20));
    }
    let outcome = if waiting.is_finished() {
        waiting
            .join()
            .map(|answer| answered(&answer))
            .unwrap_or_else(|_| "a panic".to_owned())
    } else {
        "still running".to_owned()
    };
    panic!("no permission ask appeared ({wait}); the command answered {outcome}; asks: {asked}");
}

#[test]
fn a_command_waits_on_its_permission_ask_and_follows_the_answer() {
    let _journey = process_journey_custody();
    let base = root("user-shell-ask");
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    // The default preset runs sandboxed commands unasked; this profile asks.
    let profile = layout.service.join("grapt.jsonc");
    let mut config: serde_json::Value = serde_json::from_slice(
        &fs::read(&profile).unwrap_or_else(|error| panic!("profile read: {error}")),
    )
    .unwrap_or_else(|error| panic!("profile parse: {error}"));
    config["permission"] = serde_json::json!({"shell": "ask"});
    fs::write(&profile, config.to_string())
        .unwrap_or_else(|error| panic!("profile write: {error}"));
    let provider = ProviderFixture::start(Vec::new());
    let mut child = layout.spawn(provider.address);
    let address = await_ready(&layout.service, &mut child);
    let session = create_in(address, &layout.workspace);
    let approver = approval::Attachment::open(address, "*");
    let approved = shell_in_background(address, &session, "printf approved-run");
    let answer = answer_ask(address, &session, approved, "once");
    assert_eq!(answer.0, 204, "{}", answered(&answer));
    // A recorded end ends every stream; an approver reattaches, as clients do.
    drop(approver);
    let _approver = approval::Attachment::open(address, "*");
    let denied = shell_in_background(address, &session, "printf denied-run");
    let answer = answer_ask(address, &session, denied, "reject");
    assert_eq!(answer.0, 400, "{}", answered(&answer));
    let rows = shell_rows(address, &session);
    assert_eq!(
        row(&rows, "printf approved-run")["output"]["output"],
        "approved-run"
    );
    let rejected = row(&rows, "printf denied-run");
    assert_eq!(rejected["metadata"]["outcome"], "refused", "{rejected:?}");
    assert!(
        !rejected["output"]["output"]
            .as_str()
            .unwrap_or_default()
            .ends_with("denied-run"),
        "a rejected command ran"
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    child.stop_after_witness(&layout.service);
    process_fixture::cleanup(&base);
}
