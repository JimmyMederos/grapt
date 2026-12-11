//! The checkpoint chooser in the real TUI, in a real terminal, against the
//! real service: it lists the Session's prompts newest first, Esc at every
//! stage leaves history untouched, and a confirmed choice rewinds through
//! the existing route. Each rewind's own invalidation closes the stream its
//! answer travels with; the TUI still confirms the cut it made, for a chosen
//! rewind, a rewind-then-undo and a typed `/rewind`. Vim keys and a
//! `!command` share the session with it.
// The terminal journey and its `!command` are POSIX.
#[cfg(unix)]
use super::*;

#[cfg(unix)]
fn history(address: SocketAddr, session: &str) -> String {
    json(
        address,
        "GET",
        &format!("/api/session/{session}/message"),
        "",
    )
    .to_string()
}

/// The terminal, waiting on what it shows.
#[cfg(unix)]
struct Screen<'a>(&'a Terminal);

#[cfg(unix)]
impl Screen<'_> {
    #[track_caller]
    fn shows(&self, what: &str, within: u64) {
        if self
            .0
            .wait_until(Duration::from_secs(within), |screen| screen.contains(what))
            .is_none()
        {
            panic!("TUI never showed {what:?}:\n{}", self.0.screen());
        }
    }

    #[track_caller]
    fn hides(&self, what: &str) {
        if self
            .0
            .wait_until(Duration::from_secs(10), |screen| !screen.contains(what))
            .is_none()
        {
            panic!("TUI still shows {what:?}:\n{}", self.0.screen());
        }
    }

    /// Open the chooser and choose the second most recent prompt.
    fn choose_second(&self, command: &[u8]) {
        self.0.send(command);
        self.shows("Checkpoints", 10);
        self.0.send(b"\x1b[B\r");
        self.shows("Return to checkpoint", 10);
        self.0.send(b"r");
        self.shows("Confirm", 10);
    }

    /// The TUI confirmed a rewind: it says so, never that the outcome is
    /// unknown, and the cut prompt is back in the composer.
    #[track_caller]
    fn rewound(&self, confirmed: &str, reopened: &str) {
        self.shows(confirmed, 30);
        let shown = self.0.screen();
        assert!(
            !shown.contains("Rewind outcome unknown"),
            "the TUI lost its own cut's receipt:\n{shown}"
        );
        self.shows(reopened, 10);
    }
}

/// Wait until the service's history no longer holds `prompt`.
#[cfg(unix)]
#[track_caller]
fn cut(address: SocketAddr, session: &str, prompt: &str, tui: &Terminal) -> String {
    let wait = PollDeadline::new();
    let mut after = history(address, session);
    while wait.pending() && after.contains(prompt) {
        thread::sleep(Duration::from_millis(50));
        after = history(address, session);
    }
    assert!(
        !after.contains(prompt),
        "the rewind did not cut {prompt:?}: {after}\n{}",
        tui.screen()
    );
    after
}

#[cfg(unix)]
#[test]
fn the_checkpoint_chooser_lists_cancels_cleanly_and_rewinds_on_confirmation() {
    let _journey = process_journey_custody();
    let provider = ProviderFixture::start(vec![
        Script::SuccessText("reply-one"),
        Script::SuccessText("reply-two"),
        Script::SuccessText("reply-three"),
        Script::SuccessText("reply-four"),
    ]);
    let service_root = Root(root("tui-checkpoints"));
    prepare(&service_root.0, 600_000);
    prepare_model_inventory(&service_root.0, 400_000);
    unattended(&service_root.0);
    let mut service = spawn(&service_root.0, provider.address);
    let address = await_ready(&service_root.0, &mut service);
    let workspace = Root(root("tui-checkpoints-workspace"));
    fs::create_dir_all(&workspace.0).unwrap_or_else(|error| panic!("workspace: {error}"));
    let session = seat_session(address, &workspace.0);
    let mirror = service_root.0.join("tui-profile");
    mirror_profile(&service_root.0, &mirror, address);
    let home = service_root.0.join("tui-home");
    fs::create_dir_all(&home).unwrap_or_else(|error| panic!("TUI home: {error}"));
    let tui = Terminal::spawn(
        &tui_binary(),
        &["--service", path_text(&mirror), "--session", &session],
        &[
            ("HOME", &home),
            ("GRAPT_TEST_HOME", &home),
            ("GRAPT_CONFIG_DIR", &home),
        ],
        &service_root.0.join("terminal.log"),
    );
    let screen = Screen(&tui);
    screen.shows("gpt-live", 30);
    // Every key below is sent from Vim's insert mode.
    tui.send(b"/vim\r");
    screen.shows("INSERT", 10);
    tui.send(b"first checkpoint prompt\r");
    screen.shows("reply-one", 60);
    tui.send(b"second checkpoint prompt\r");
    screen.shows("reply-two", 60);
    // A typed command is no prompt: the chooser does not list it. The reply
    // can paint before its turn settles; a refused command keeps its draft,
    // so Enter sends it again.
    permission_residuals::wait_session_idle(address, &session);
    tui.send(b"!echo cp-$((3*3))\r");
    for _ in 0..10 {
        if tui
            .wait_until(Duration::from_secs(5), |shown| shown.contains("cp-9"))
            .is_some()
        {
            break;
        }
        if tui.screen().contains("A turn is running") {
            tui.send(b"\r");
        }
    }
    screen.shows("cp-9", 5);
    let before = history(address, &session);

    tui.send(b"/rewind\r");
    screen.shows("Checkpoints", 10);
    let listed = tui.screen();
    for row in [
        "#1",
        "second checkpoint prompt",
        "#2",
        "first checkpoint prompt",
    ] {
        assert!(listed.contains(row), "{row} is not listed:\n{listed}");
    }
    assert!(!listed.contains("#3"), "a !command was listed:\n{listed}");
    // Esc from the list, the choices and the confirmation runs nothing.
    tui.send(b"\x1b");
    screen.hides("Checkpoints");
    screen.choose_second(b"/checkpoints\r");
    for back in ["Return to checkpoint", "Checkpoints"] {
        tui.send(b"\x1b");
        screen.shows(back, 10);
    }
    tui.send(b"\x1b");
    screen.hides("Checkpoints");
    assert_eq!(
        history(address, &session),
        before,
        "a cancelled choice changed history"
    );

    confirmed_rewinds(&tui, address, &session);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 4);
    drop(tui);
    service.stop_after_witness(&service_root.0);
}

/// A chosen rewind, a rewind-then-undo and a typed `/rewind`, each confirmed
/// by the TUI though its own invalidation closed the stream it was sent on.
#[cfg(unix)]
fn confirmed_rewinds(tui: &Terminal, address: SocketAddr, session: &str) {
    let screen = Screen(tui);
    screen.choose_second(b"/rewind\r");
    tui.send(b"\r");
    // The confirmed choice runs `/rewind 2` through the existing route.
    let after = cut(address, session, "first checkpoint prompt", tui);
    assert!(!after.contains("second checkpoint prompt"), "{after}");
    screen.rewound("Conversation rewound", "first checkpoint prompt");

    // Rewind-then-undo: the same cut, then its pointer to /undo.
    permission_residuals::wait_session_idle(address, session);
    tui.send(b"\r");
    screen.shows("reply-three", 60);
    permission_residuals::wait_session_idle(address, session);
    tui.send(b"/checkpoints\r");
    screen.shows("Checkpoints", 10);
    tui.send(b"\r");
    screen.shows("Return to checkpoint", 10);
    tui.send(b"b");
    screen.shows("Confirm", 10);
    tui.send(b"\r");
    cut(address, session, "first checkpoint prompt", tui);
    screen.rewound("Run /undo to review", "first checkpoint prompt");

    // A typed rewind takes the same path.
    permission_residuals::wait_session_idle(address, session);
    tui.send(b"\r");
    screen.shows("reply-four", 60);
    permission_residuals::wait_session_idle(address, session);
    tui.send(b"/rewind 1\r");
    cut(address, session, "first checkpoint prompt", tui);
    screen.rewound("Conversation rewound", "first checkpoint prompt");
}
