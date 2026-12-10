//! Redo re-applies what the last file undo restored, through the same
//! journal and conflict checks, and refuses rather than overwrite later work.
use super::*;

fn redo_preview(address: SocketAddr, session: &str) -> (u16, serde_json::Value) {
    let (status, bytes) = request(
        address,
        "POST",
        &format!("/api/session/{session}/redo/preview"),
        "{}",
    );
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("redo preview response was not JSON: {error}"));
    (status, body)
}

fn restore(address: SocketAddr, session: &str, verb: &str, body: &str) -> (u16, serde_json::Value) {
    let (status, bytes) = request(
        address,
        "POST",
        &format!("/api/session/{session}/{verb}"),
        body,
    );
    let answer = serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("{verb} response was not JSON: {error}"));
    (status, answer)
}

fn bytes(path: &Path) -> Option<Vec<u8>> {
    fs::read(path).ok()
}

/// One turn that overwrites a binary file and creates another, run to idle.
struct Edited {
    service: PathBuf,
    workspace: PathBuf,
    child: process_fixture::ManagedChild,
    address: SocketAddr,
    session: String,
    _approver: approval::Attachment,
    _provider: ProviderFixture,
}

const BEFORE: &[u8] = b"\0\xffbefore\r\n";

/// `asks` services ask before each edit, and the edits are approved; others
/// run them unasked.
fn edited(label: &str, asks: bool) -> Edited {
    let service = root(&format!("{label}-service"));
    prepare(&service, 120_000);
    if asks {
        attended(&service);
    } else {
        unattended(&service);
    }
    let workspace = workspace(&format!("{label}-workspace"));
    fs::write(workspace.join("binary.dat"), BEFORE)
        .unwrap_or_else(|error| panic!("binary fixture write: {error}"));
    let scripts = vec![
        Script::ToolInput {
            call: "call_redo_create",
            tool: "write",
            arguments: serde_json::json!({"path":"created.txt","content":"created"}),
        },
        Script::ToolInput {
            call: "call_redo_replace",
            tool: "write",
            arguments: serde_json::json!({"path":"binary.dat","content":"replacement"}),
        },
        Script::Success,
    ];
    let provider = ProviderFixture::start(scripts);
    let mut child = spawn(&service, provider.address);
    let address = await_ready(&service, &mut child);
    let approver = approval::Attachment::open(address, "*");
    let session = create_in(address, &workspace);
    prompt(address, &session, "msg_redo_edit");
    if asks {
        compaction_continuity::approve_batch(
            address,
            &session,
            &["call_redo_create", "call_redo_replace"],
        );
    }
    wait_calls(&provider.calls, 3);
    permission_residuals::wait_session_idle(address, &session);
    Edited {
        service,
        workspace,
        child,
        address,
        session,
        _approver: approver,
        _provider: provider,
    }
}

impl Edited {
    fn undo(&self) {
        let selected = preview(self.address, &self.session);
        let (status, receipt) = restore(self.address, &self.session, "undo", &undo_body(&selected));
        assert_eq!(
            (status, &receipt["data"]["status"]),
            (200, &"applied".into()),
            "{receipt}"
        );
        assert_eq!(
            bytes(&self.workspace.join("binary.dat")).as_deref(),
            Some(BEFORE)
        );
        assert!(!self.workspace.join("created.txt").exists());
    }

    fn redo(&self) {
        let (status, selected) = redo_preview(self.address, &self.session);
        assert_eq!(status, 200, "{selected}");
        let mut paths = selected["data"]["paths"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        paths.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
        assert_eq!(
            serde_json::Value::Array(paths),
            serde_json::json!(["binary.dat", "created.txt"])
        );
        let (status, receipt) = restore(self.address, &self.session, "redo", &undo_body(&selected));
        assert_eq!(
            (status, &receipt["data"]["status"]),
            (200, &"applied".into()),
            "{receipt}"
        );
        self.assert_edited();
    }

    fn assert_edited(&self) {
        assert_eq!(
            bytes(&self.workspace.join("binary.dat")).as_deref(),
            Some(&b"replacement"[..])
        );
        assert_eq!(
            bytes(&self.workspace.join("created.txt")).as_deref(),
            Some(&b"created"[..])
        );
    }

    fn finish(mut self) {
        self.child.stop_after_witness(&self.service);
        process_fixture::cleanup(&self.workspace);
        process_fixture::cleanup(&self.service);
    }
}

#[test]
fn redo_re_applies_an_undone_turn_byte_for_byte_and_cycles_again() {
    let _journey = process_journey_custody();
    let edited = edited("redo-cycle", true);
    // Nothing is undone yet, so there is nothing to redo.
    let (status, refused) = redo_preview(edited.address, &edited.session);
    assert_eq!(status, 409, "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .is_some_and(|message| message.contains("Run /undo first")),
        "{refused}"
    );
    edited.undo();
    edited.redo();
    // A redone turn is undone and redone again, each through its own
    // journal operation.
    edited.undo();
    edited.redo();
    // A repeated redo has nothing left to re-apply.
    let (status, refused) = redo_preview(edited.address, &edited.session);
    assert_eq!(status, 409, "{refused}");
    edited.assert_edited();
    edited.finish();
}

#[test]
fn redo_refuses_after_an_outside_edit_and_keeps_that_edit() {
    let _journey = process_journey_custody();
    let edited = edited("redo-conflict", true);
    edited.undo();
    let (status, selected) = redo_preview(edited.address, &edited.session);
    assert_eq!(status, 200, "{selected}");
    let human = edited.workspace.join("binary.dat");
    write(&human, "a person's later edit");
    let (status, refused) = redo_preview(edited.address, &edited.session);
    assert_eq!(status, 409, "{refused}");
    // The reviewed redo is refused as well; nothing is overwritten.
    let (status, refused) = restore(
        edited.address,
        &edited.session,
        "redo",
        &undo_body(&selected),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(read(&human), "a person's later edit");
    assert!(!edited.workspace.join("created.txt").exists());
    edited.finish();
}

#[test]
fn redo_is_refused_in_plan_mode_and_applies_only_once_a_command_ends() {
    let _journey = process_journey_custody();
    let edited = edited("redo-refusals", false);
    edited.undo();
    let (status, selected) = redo_preview(edited.address, &edited.session);
    assert_eq!(status, 200, "{selected}");
    let body = undo_body(&selected);

    let preset = format!("/api/session/{}/preset", edited.session);
    assert_eq!(
        request(edited.address, "POST", &preset, r#"{"preset":"plan"}"#).0,
        204
    );
    for (status, refused) in [
        redo_preview(edited.address, &edited.session),
        restore(edited.address, &edited.session, "redo", &body),
    ] {
        assert_eq!(status, 400, "{refused}");
        assert!(
            refused["message"]
                .as_str()
                .is_some_and(|message| message.contains("Plan mode")),
            "{refused}"
        );
    }
    assert_eq!(
        request(edited.address, "POST", &preset, r#"{"preset":"implement"}"#).0,
        204
    );

    // A typed command that is still running holds the Session.
    let (address, session) = (edited.address, edited.session.clone());
    let running = thread::spawn(move || {
        request_with_read_timeout(
            address,
            "POST",
            &format!("/api/session/{session}/shell"),
            r#"{"command":"echo started > started; sleep 3"}"#,
            Duration::from_secs(60),
        )
    });
    let started = edited.workspace.join("started");
    let wait = PollDeadline::new();
    while wait.pending() && !started.is_file() && !running.is_finished() {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(started.is_file(), "the command never started ({wait})");
    // The preview only reads, as an undo preview does; the redo itself waits
    // for the Session.
    let (status, previewed) = redo_preview(edited.address, &edited.session);
    assert_eq!(status, 200, "{previewed}");
    let (status, refused) = restore(edited.address, &edited.session, "redo", &body);
    assert_eq!(status, 409, "{refused}");
    let finished = running
        .join()
        .unwrap_or_else(|_| panic!("command thread panicked"));
    assert_eq!(finished.0, 204, "{}", String::from_utf8_lossy(&finished.1));
    fs::remove_file(&started).unwrap_or_else(|error| panic!("marker removal: {error}"));
    // Neither refusal wrote anything, and the redo still applies after.
    assert_eq!(
        bytes(&edited.workspace.join("binary.dat")).as_deref(),
        Some(BEFORE)
    );
    assert!(!edited.workspace.join("created.txt").exists());
    edited.redo();
    edited.finish();
}
