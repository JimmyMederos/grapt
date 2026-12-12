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
    let body = if healthy {
        r#"case "$1 $2" in
  "status --all") cat "$dir/all.json" ;;
  "status --project") cat "$dir/seats.json" ;;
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
    let mut bridge =
        StateEngineBridge::with_locate(wake, Box::new(move |_| Some(se.clone())), None);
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
    let mut bridge =
        StateEngineBridge::with_locate(wake, Box::new(move |_| Some(se.clone())), None);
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
    let mut absent = StateEngineBridge::with_locate(wake, Box::new(|_| None), None);
    absent.observe(Some("/nonexistent-se"));
    let _ = woke.recv_timeout(Duration::from_secs(5));
    absent.poll();
    assert_eq!(absent.current(), StateEngineSnapshot::default());
    Ok(())
}

#[test]
fn a_start_that_timed_out_keeps_its_command_for_later_reads() {
    use grapt_cli::stateengine_runtime::{
        BinarySource, DisabledBy, ResolvedBinary, StateEngineRuntimeStatus, Unavailable,
    };
    let binary = ResolvedBinary {
        path: PathBuf::from("/opt/se/bin/se"),
        source: BinarySource::Path,
    };
    assert_eq!(
        usable(StateEngineRuntimeStatus::Unavailable(
            Unavailable::TimedOut {
                binary: binary.clone()
            }
        )),
        Some(binary.path.clone())
    );
    assert_eq!(
        usable(StateEngineRuntimeStatus::Unavailable(
            Unavailable::NotInstalled
        )),
        None
    );
    assert_eq!(
        usable(StateEngineRuntimeStatus::Unavailable(Unavailable::Failed {
            binary,
            code: Some(1),
            stderr: String::new(),
        })),
        None
    );
    assert_eq!(
        usable(StateEngineRuntimeStatus::Disabled(DisabledBy::Variable)),
        None
    );
}
