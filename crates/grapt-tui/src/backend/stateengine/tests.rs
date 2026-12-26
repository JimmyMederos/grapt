//! StateEngine reports as `se` prints them, and the bridge against a fake
//! `se` script. No test starts or changes a real host.
use super::*;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn all_projects(root: &str) -> serde_json::Value {
    json!({"schema": "se.status/v1", "projects": {"items": [
        {"id": "prj_app", "name": "app", "root": root, "agents_running": 2,
         "owner_unread": 1, "errors": []},
        {"id": "prj_broken", "name": "broken", "root": null, "agents_running": null,
         "owner_unread": null, "errors": [{"code": "unreadable"}]},
        {"id": "--home", "name": "hostile", "root": "/", "agents_running": 0,
         "owner_unread": 0, "errors": []}
    ], "window": {}, "next": null}})
}

fn project_seats() -> serde_json::Value {
    let present = |activity: &str| json!({"state": "present", "value": {"activity": activity, "detail": "", "quiet_seconds": 3}});
    json!({"agents": {"items": [
        {"id": "ag_claude", "name": "reviewer", "role": "review", "provider": "claude",
         "model": "claude-opus-5-5", "session": {"state": "running"},
         "provider_activity": present("working")},
        {"id": "ag_codex", "name": "builder", "role": null, "provider": "codex", "model": null,
         "session": {"state": "running"}, "provider_activity": present("turn-completed")},
        {"id": "ag_grapt", "name": "Prime", "provider": "grapt", "model": "m",
         "session": {"state": "stopped"}},
        {"id": "ag_login", "name": "blocked", "provider": "claude",
         "session": {"state": "running"}, "provider_activity": present("authentication-required")},
        {"id": "ag_blind", "name": "unseen", "provider": "codex", "session": {"state": "running"},
         "provider_activity": {"state": "unreadable", "source": "turns", "reason": "locked"}},
        {"id": "", "name": "nameless-id", "provider": "codex", "session": {"state": "running"}}
    ]}})
}

#[test]
fn reports_parse_leniently_and_keep_unknown_counts_unknown() {
    let projects = parse::projects(&all_projects("/work/app"));
    assert_eq!(
        projects.len(),
        2,
        "an id that reads as an option is dropped"
    );
    assert_eq!(projects[0].agents_running, Some(2));
    assert_eq!(projects[1].agents_running, None);
    assert_eq!(projects[1].root, None);
    assert_eq!(projects[1].errors, 1);
    let seats = parse::seats(&project_seats());
    let activity: Vec<_> = seats
        .iter()
        .map(|s| (s.name.as_str(), s.activity))
        .collect();
    assert_eq!(
        activity,
        [
            ("reviewer", SeatActivity::Working),
            ("builder", SeatActivity::Idle),
            ("Prime", SeatActivity::Stopped),
            ("blocked", SeatActivity::Attention),
            ("unseen", SeatActivity::Unknown),
        ]
    );
    assert_eq!(seats[0].model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(seats[1].role, None);
    assert!(parse::projects(&json!({"projects": null})).is_empty());
}

#[test]
fn the_workspace_belongs_to_the_deepest_root_holding_it_by_whole_components() {
    let row = |id: &str, root: &str| ProjectRow {
        id: id.into(),
        name: id.into(),
        root: Some(root.into()),
        agents_running: Some(0),
        owner_unread: Some(0),
        errors: 0,
    };
    let projects = [
        row("outer", "/nonexistent-se/work"),
        row("inner", "/nonexistent-se/work/app"),
    ];
    let owner = |dir: &str| parse::owning(&projects, dir).map(|p| p.id);
    assert_eq!(owner("/nonexistent-se/work/app").as_deref(), Some("inner"));
    assert_eq!(
        owner("/nonexistent-se/work/app/src/x").as_deref(),
        Some("inner")
    );
    assert_eq!(
        owner("/nonexistent-se/work/application").as_deref(),
        Some("outer")
    );
    assert_eq!(owner("/nonexistent-se/elsewhere"), None);
}

struct Fake {
    root: PathBuf,
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.root);
    }
}

/// A fake `se` answering status reads from files beside it and logging argv.
fn fake(label: &str, healthy: bool) -> Result<(Fake, PathBuf, PathBuf)> {
    let root = std::env::temp_dir().join(format!("grapt-se-bridge-{label}-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("src"))?;
    let workspace = std::fs::canonicalize(&workspace)?;
    let root_text = workspace.to_str().ok_or("workspace path")?;
    std::fs::write(root.join("all.json"), all_projects(root_text).to_string())?;
    std::fs::write(root.join("seats.json"), project_seats().to_string())?;
    std::fs::write(root.join("history.json"), history_page().to_string())?;
    let body = if healthy {
        r#"case "$1 $2" in
  "status --all") cat "$dir/all.json" ;;
  "status --project") cat "$dir/seats.json" ;;
  "history --project") cat "$dir/history.json" ;;
  "msg send") cat > "$dir/body"; echo '{}' ;;
  stop*) echo '{}' ;;
  *) exit 9 ;;
esac"#
    } else {
        "echo 'host unavailable' >&2; exit 1"
    };
    let se = root.join("se");
    std::fs::write(
        &se,
        format!("#!/bin/sh\ndir=$(dirname \"$0\")\necho \"$*\" >> \"$dir/calls.log\"\n{body}\n"),
    )?;
    std::fs::set_permissions(&se, std::fs::Permissions::from_mode(0o700))?;
    Ok((Fake { root }, se, workspace))
}

/// Poll the bridge until `done` holds for what it shows, refreshing again
/// if a spawn raced another test's fork of the freshly written script.
fn settle(
    bridge: &mut StateEngineBridge,
    woke: &std::sync::mpsc::Receiver<()>,
    done: impl Fn(&StateEngineSnapshot) -> bool,
) -> Result<StateEngineSnapshot> {
    for _ in 0..40 {
        let _ = woke.recv_timeout(Duration::from_millis(250));
        bridge.poll();
        if done(&bridge.current) {
            return Ok(bridge.current());
        }
        bridge.request(StateEngineRequest::Refresh);
    }
    Err(format!("bridge never settled: {:?}", bridge.current).into())
}

fn calls(fake: &Fake) -> Vec<String> {
    std::fs::read_to_string(fake.root.join("calls.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_bridge_finds_the_workspace_project_and_stops_exactly_the_chosen_seat() -> Result {
    let (fake, se, workspace) = fake("healthy", true)?;
    let (wake, woke) = std::sync::mpsc::sync_channel(1);
    let mut bridge = StateEngineBridge::with_locate(
        wake,
        Box::new(move || Box::pin(std::future::ready(Some(se.clone())))),
        None,
    );
    bridge.observe(workspace.join("src").to_str());
    let snapshot = settle(&mut bridge, &woke, |s| !s.seats.is_empty())?;
    assert!(snapshot.available);
    assert_eq!(snapshot.projects.len(), 2);
    assert_eq!(
        snapshot.active_project.map(|p| p.id).as_deref(),
        Some("prj_app")
    );
    assert_eq!(snapshot.seats.len(), 5);
    assert!(calls(&fake).contains(&"status --project prj_app --json".to_owned()));

    bridge.request(StateEngineRequest::StopSeat {
        project_id: "prj_app".into(),
        agent_id: "ag_claude".into(),
    });
    // A hostile id never reaches `se` as an option.
    bridge.request(StateEngineRequest::StopSeat {
        project_id: "prj_app".into(),
        agent_id: "--all".into(),
    });
    for _ in 0..40 {
        if calls(&fake).contains(&"stop ag_claude --project prj_app --json".to_owned()) {
            break;
        }
        let _ = woke.recv_timeout(Duration::from_millis(250));
    }
    let log = calls(&fake);
    assert!(
        log.contains(&"stop ag_claude --project prj_app --json".to_owned()),
        "{log:?}"
    );
    assert!(
        !log.iter().any(|call| call.contains("--all --project")),
        "{log:?}"
    );
    Ok(())
}

#[test]
fn a_failing_or_absent_stateengine_leaves_an_empty_unavailable_snapshot() -> Result {
    let (fake, se, workspace) = fake("failing", false)?;
    let (wake, woke) = std::sync::mpsc::sync_channel(1);
    let mut bridge = StateEngineBridge::with_locate(
        wake,
        Box::new(move || Box::pin(std::future::ready(Some(se.clone())))),
        None,
    );
    bridge.observe(workspace.to_str());
    for _ in 0..40 {
        if !calls(&fake).is_empty() {
            break;
        }
        let _ = woke.recv_timeout(Duration::from_millis(250));
    }
    bridge.poll();
    assert!(!calls(&fake).is_empty(), "the failing se was asked");
    assert_eq!(bridge.current(), StateEngineSnapshot::default());

    let (wake, woke) = std::sync::mpsc::sync_channel(1);
    let mut absent =
        StateEngineBridge::with_locate(wake, Box::new(|| Box::pin(std::future::ready(None))), None);
    absent.observe(Some("/nonexistent-se"));
    let _ = woke.recv_timeout(Duration::from_secs(5));
    absent.poll();
    assert_eq!(absent.current(), StateEngineSnapshot::default());
    Ok(())
}

#[test]
fn every_message_settles_once_even_without_stateengine_or_queue_room() -> Result {
    let (wake, woke) = std::sync::mpsc::sync_channel(1);
    // The first round is slow to find no `se`, so later messages pile up.
    let mut bridge = StateEngineBridge::with_locate(
        wake,
        Box::new(|| {
            std::thread::sleep(Duration::from_millis(300));
            Box::pin(std::future::ready(None))
        }),
        None,
    );
    let total = u64::try_from(SEND_QUEUE)? + 2;
    for send_id in 0..total {
        bridge.request(StateEngineRequest::SendSeatMessage {
            send_id,
            project_id: "prj_app".into(),
            agent_id: "ag_claude".into(),
            text: format!("message {send_id}"),
        });
    }
    let snapshot = settle(&mut bridge, &woke, |s| s.sent.len() == SEND_QUEUE + 2)?;
    let mut ids: Vec<u64> = snapshot
        .sent
        .iter()
        .map(|outcome| outcome.send_id)
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        (0..total).collect::<Vec<_>>(),
        "each settles exactly once"
    );
    let reason = |id: u64| {
        snapshot
            .sent
            .iter()
            .find(|outcome| outcome.send_id == id)
            .and_then(|outcome| outcome.result.clone().err())
            .map(|refusal| refusal.to_string())
    };
    assert_eq!(reason(0).as_deref(), Some("StateEngine is not running"));
    assert_eq!(
        reason(total - 1).as_deref(),
        Some("too many messages are still sending")
    );
    Ok(())
}

#[test]
fn queued_messages_settle_as_refused_once_the_bridge_is_poisoned() -> Result {
    let (wake, _woke) = std::sync::mpsc::sync_channel(1);
    // The worker holds its first job inside `locate` until released.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let mut bridge = StateEngineBridge::with_locate(
        wake,
        Box::new(move || {
            let _ = held.recv();
            Box::pin(std::future::ready(None))
        }),
        None,
    );
    for send_id in [1, 2] {
        bridge.request(StateEngineRequest::SendSeatMessage {
            send_id,
            project_id: "prj_app".into(),
            agent_id: "ag_claude".into(),
            text: "hello".into(),
        });
    }
    let shared = bridge.shared.clone().ok_or("a worker runs")?;
    let _ = std::thread::spawn(move || {
        let _held = shared.0.lock();
        panic!("poison the bridge");
    })
    .join();
    assert!(bridge.poll(), "losing the bridge is a change to show");
    let snapshot = bridge.current();
    assert!(!snapshot.available);
    let refused: Vec<_> = snapshot
        .sent
        .iter()
        .map(|outcome| (outcome.send_id, outcome.result.clone()))
        .collect();
    assert_eq!(
        refused,
        [
            (1, Err(SendRefusal::NoBridge)),
            (2, Err(SendRefusal::NoBridge))
        ]
    );
    // Nothing settles twice, and a later message is refused at once.
    assert!(!bridge.poll());
    bridge.request(StateEngineRequest::SendSeatMessage {
        send_id: 3,
        project_id: "prj_app".into(),
        agent_id: "ag_claude".into(),
        text: "again".into(),
    });
    assert!(bridge
        .current()
        .sent
        .iter()
        .any(|o| o.send_id == 3 && o.result == Err(SendRefusal::NoBridge)));
    let _ = release.send(());
    Ok(())
}

/// A `se history --newest --json` page as StateEngine prints it: newest first.
fn history_page() -> serde_json::Value {
    let event = |kind: &str, actor: serde_json::Value, payload: serde_json::Value| json!({"event_id": "ev", "kind": kind, "recorded_at": "t", "actor": actor, "payload": payload});
    let seat = json!({"kind": "agent", "id": "ag_claude", "name": "reviewer"});
    let owner = json!({"kind": "owner", "id": "hu_1", "name": "owner"});
    let tool = |phase: &str, outcome: Option<&str>, name: &str| {
        json!({"metadata": {"kind": "captured-tool", "captured_tool": {
            "tool": {"Known": name}, "phase": phase, "outcome": outcome, "provider": "Claude"}}})
    };
    json!({"schema": "se.history-page/v1", "consistency": "live", "read_at": "c", "items": [
        event("session.stopped", seat.clone(), json!({})),
        event("session.turn", seat.clone(), json!({"body": {"text": "## Done\n\nAll **green**."}})),
        event("transcript.event", seat.clone(), json!({"metadata": {"kind": "api-request"}})),
        event("transcript.event", seat.clone(), tool("Completed", Some("Failed"), "Edit")),
        event("transcript.event", seat.clone(), tool("Completed", Some("Succeeded"), "Bash")),
        event("transcript.event", seat.clone(), json!({"metadata": {"kind": "data-flow-records"}})),
        event("transcript.event", seat.clone(), tool("Called", None, "Bash")),
        event("session.turn", seat.clone(), json!({"body": {}})),
        event("message.sent", owner, json!({"body": {"text": "Please run the tests"}})),
        event("session.started", seat, json!({})),
        {"kind": "session.turn"}
    ]})
}

#[test]
fn history_reads_oldest_first_collapses_tool_calls_and_skips_capture_noise() {
    let entries = history::entries(&history_page());
    assert_eq!(
        entries,
        [
            SeatEntry::System("Session started".into()),
            SeatEntry::Message {
                from: "owner".into(),
                owner: true,
                text: "Please run the tests".into()
            },
            SeatEntry::Tool {
                name: "Bash".into(),
                outcome: ToolOutcome::Succeeded
            },
            SeatEntry::Tool {
                name: "Edit".into(),
                outcome: ToolOutcome::Failed
            },
            SeatEntry::Turn {
                role: Role::Assistant,
                text: "## Done\n\nAll **green**.".into()
            },
            SeatEntry::System("Session stopped".into()),
        ]
    );
    assert!(history::entries(&json!({"items": "garbage"})).is_empty());
}

#[test]
fn a_viewed_seat_reads_its_history_and_messages_go_on_stdin() -> Result {
    let (fake, se, workspace) = fake("view", true)?;
    let (wake, woke) = std::sync::mpsc::sync_channel(1);
    let mut bridge = StateEngineBridge::with_locate(
        wake,
        Box::new(move || Box::pin(std::future::ready(Some(se.clone())))),
        None,
    );
    bridge.observe(workspace.to_str());
    bridge.request(StateEngineRequest::ViewSeat {
        project_id: "prj_app".into(),
        agent_id: "ag_claude".into(),
    });
    let snapshot = settle(&mut bridge, &woke, |s| {
        s.seat_view
            .as_ref()
            .is_some_and(|view| !view.entries.is_empty())
    })?;
    let view = snapshot.seat_view.ok_or("no seat view")?;
    assert_eq!(view.seat.map(|seat| seat.name).as_deref(), Some("reviewer"));
    assert_eq!(view.entries.len(), 6);
    assert!(calls(&fake).contains(
        &"history --project prj_app --agent ag_claude --newest --limit 40 --json".to_owned()
    ));

    let text = "--project evil\nship it \u{1F680}";
    bridge.request(StateEngineRequest::SendSeatMessage {
        send_id: 7,
        project_id: "prj_app".into(),
        agent_id: "ag_claude".into(),
        text: text.into(),
    });
    // A hostile seat id never reaches `se`, and its refusal says so.
    bridge.request(StateEngineRequest::SendSeatMessage {
        send_id: 8,
        project_id: "prj_app".into(),
        agent_id: "--all".into(),
        text: "x".into(),
    });
    let sent = settle(&mut bridge, &woke, |s| s.sent.len() == 2)?;
    assert_eq!(
        sent.sent,
        [
            SendOutcome {
                send_id: 7,
                result: Ok(())
            },
            SendOutcome {
                send_id: 8,
                result: Err(super::SendRefusal::ForeignId)
            },
        ]
    );
    assert_eq!(std::fs::read_to_string(fake.root.join("body"))?, text);
    let log = calls(&fake);
    assert!(
        log.contains(&"msg send --project prj_app ag_claude - --json".to_owned()),
        "{log:?}"
    );
    assert!(
        !log.iter()
            .any(|call| call.starts_with("msg") && call.contains("--all")),
        "{log:?}"
    );

    bridge.request(StateEngineRequest::CloseSeatView);
    settle(&mut bridge, &woke, |s| s.seat_view.is_none())?;
    Ok(())
}

#[test]
fn dropping_a_shared_bridge_joins_an_unanswered_lookup() -> Result {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let (wake, _woke) = std::sync::mpsc::sync_channel(1);
    let (started, entered) = std::sync::mpsc::sync_channel(1);
    let (held, closed) = std::sync::mpsc::channel::<()>();
    let mut bridge = StateEngineBridge::with_locate(
        wake,
        Box::new(move || {
            let started = started.clone();
            let held = held.clone();
            Box::pin(async move {
                let _held = held;
                let _ = started.try_send(());
                tokio::time::sleep(Duration::from_secs(15)).await;
                None
            })
        }),
        None,
    );
    bridge.runtime = Some(runtime.handle().clone());
    bridge.observe(Some("/project"));
    entered.recv_timeout(Duration::from_secs(5))?;
    let begin = tokio::time::Instant::now();
    drop(bridge);
    assert!(begin.elapsed() < Duration::from_secs(5));
    assert_eq!(
        closed.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    );
    Ok(())
}
