//! `!command` in the real TUI, in a real terminal, against the real service:
//! the command's output reaches the transcript without a provider call, a bare
//! `!` runs nothing and keeps its draft, and Vim mode sends a `!command` from
//! its insert mode.
// The commands are POSIX shell.
#[cfg(unix)]
use super::*;

#[cfg(unix)]
#[test]
fn a_bang_command_reaches_the_transcript_and_a_bare_bang_keeps_its_draft() {
    let _journey = process_journey_custody();
    let provider = ProviderFixture::start(Vec::new());
    let service_root = Root(root("tui-bang-shell"));
    prepare(&service_root.0, 600_000);
    prepare_model_inventory(&service_root.0, 400_000);
    unattended(&service_root.0);
    let mut service = spawn(&service_root.0, provider.address);
    let address = await_ready(&service_root.0, &mut service);
    // The Session works in its own directory, beside the service's state.
    let workspace = Root(root("tui-bang-shell-workspace"));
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
    let shows = |what: &str, within: u64| {
        if tui
            .wait_until(Duration::from_secs(within), |screen| screen.contains(what))
            .is_none()
        {
            panic!("TUI never showed {what:?}:\n{}", tui.screen());
        }
    };
    tui.takes_commands("gpt-live");

    tui.send(b"!\r");
    shows("Type a command after !", 10);
    // The refused draft is still in the composer: erase it before typing on.
    tui.send(b"\x7f");
    // The typed text never contains the product of the arithmetic, so the
    // number on screen is the command's output, read back from history.
    tui.send(b"!echo bang-$((6*7))\r");
    if tui
        .wait_until(Duration::from_secs(60), |screen| screen.contains("bang-42"))
        .is_none()
    {
        // The notice is cut to the terminal width; ask the service directly.
        let (status, body) = request(
            address,
            "POST",
            &format!("/api/session/{session}/shell"),
            r#"{"command":"echo direct"}"#,
        );
        panic!(
            "TUI never showed the output; a direct run answered {status} {}:\n{}",
            String::from_utf8_lossy(&body),
            tui.screen()
        );
    }
    shows("Shell", 5);

    tui.send(b"/vim\r");
    shows("INSERT", 10);
    tui.send(b"!echo vim-$((5*5))\r");
    shows("vim-25", 60);
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        0,
        "a !command reached the provider"
    );
    let rows = json(
        address,
        "GET",
        &format!("/api/session/{session}/message"),
        "",
    );
    let mut commands: Vec<_> = rows["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["type"] == "shell")
        .filter_map(|row| row["command"].as_str().map(str::to_owned))
        .collect();
    commands.sort();
    assert_eq!(
        commands,
        ["echo bang-$((6*7))", "echo vim-$((5*5))"],
        "a bare ! must record nothing"
    );
    drop(tui);
    service.stop_after_witness(&service_root.0);
}
