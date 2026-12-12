//! Discovery, policy and `se up --json` handling against a fake `se` script.
//! No test here starts a real StateEngine host.

use super::*;
use crate::testfs::ScratchDir;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const RUNNING: &str = r#"{"schema":"se.runtime-start/v1","state":"running","process":{"pid":4242,"started_at":"t","exe":"se","machine_id":"m"},"generation":7,"endpoint":"fixture-endpoint"}"#;

/// A fake `se` that records each invocation beside itself, then runs `body`.
#[cfg(unix)]
fn fake(directory: &Path, body: &str) -> Result<PathBuf> {
    let path = directory.join("se");
    let log = directory.join("calls.log");
    std::fs::write(
        &path,
        format!("#!/bin/sh\necho \"$*\" >> '{}'\n{body}\n", log.display()),
    )?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    Ok(path)
}

#[cfg(unix)]
fn calls(directory: &Path) -> Result<Vec<String>> {
    match std::fs::read_to_string(directory.join("calls.log")) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn path_binary(path: PathBuf) -> ResolvedBinary {
    ResolvedBinary {
        path,
        source: BinarySource::Path,
    }
}

#[cfg(unix)]
fn unguarded(binary: ResolvedBinary) -> Resolved {
    Resolved {
        binary,
        #[cfg(any(target_os = "linux", windows))]
        _guard: None,
    }
}

/// Run `se up`, retrying only a spawn refused because another test thread's
/// fork briefly held the freshly written script open (`ETXTBSY`).
#[cfg(unix)]
async fn run_up(binary: &ResolvedBinary, allowance: Duration) -> StateEngineRuntimeStatus {
    let mut status = up(unguarded(binary.clone()), allowance).await;
    for _ in 0..20 {
        if !matches!(
            status,
            StateEngineRuntimeStatus::Unavailable(Unavailable::Spawn { .. })
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        status = up(unguarded(binary.clone()), allowance).await;
    }
    status
}

#[cfg(unix)]
fn launch(current_exe: &Path, search: Option<&Path>) -> Launch {
    Launch {
        disabled: None,
        current_exe: Some(current_exe.to_path_buf()),
        search: search.map(|path| path.as_os_str().to_owned()),
        allowance: Duration::from_secs(10),
    }
}

fn located(current_exe: &Path, search: Option<&Path>) -> Result<Option<(PathBuf, BinarySource)>> {
    Ok(resolve(current_exe, search.map(Path::as_os_str))
        .map_err(|reason| reason.to_string())?
        .map(|resolved| (resolved.binary.path, resolved.binary.source)))
}

#[test]
fn policy_disables_debug_builds_unless_opted_in_and_the_variable_always_wins() {
    let none = |_: &str| None;
    let enabled = |name: &str| (name == ENABLE_VARIABLE).then(|| OsString::from("1"));
    let enabled_loosely = |name: &str| (name == ENABLE_VARIABLE).then(|| OsString::from("yes"));
    let both = |name: &str| {
        Some(OsString::from(if name == ENABLE_VARIABLE {
            "1"
        } else {
            ""
        }))
    };
    assert_eq!(policy(none, false), None);
    assert_eq!(policy(none, true), Some(DisabledBy::DevelopmentBuild));
    assert_eq!(policy(enabled, true), None);
    assert_eq!(
        policy(enabled_loosely, true),
        Some(DisabledBy::DevelopmentBuild)
    );
    assert_eq!(policy(both, false), Some(DisabledBy::Variable));
    assert_eq!(policy(both, true), Some(DisabledBy::Variable));
}

#[cfg(unix)]
#[test]
fn discovery_prefers_a_regular_sibling_then_path_and_refuses_linked_siblings() -> Result {
    let root = ScratchDir::new("se-discovery")?;
    let install = root.join("install");
    let path = root.join("path");
    std::fs::create_dir(&install)?;
    std::fs::create_dir(&path)?;
    let grapt = install.join("grapt");
    std::fs::write(&grapt, b"grapt")?;
    let on_path = fake(&path, "exit 0")?;

    assert_eq!(located(&grapt, None)?, None, "nothing is installed");
    assert_eq!(
        located(&grapt, Some(&path))?,
        Some((on_path.clone(), BinarySource::Path))
    );

    // A symlinked sibling is not trusted; PATH still serves.
    std::os::unix::fs::symlink(&on_path, install.join("se"))?;
    assert_eq!(
        located(&grapt, Some(&path))?,
        Some((on_path.clone(), BinarySource::Path))
    );
    std::fs::remove_file(install.join("se"))?;

    // A hard-link alias is not a single-link regular file either.
    std::fs::hard_link(&on_path, install.join("se"))?;
    assert_eq!(
        located(&grapt, Some(&path))?,
        Some((on_path.clone(), BinarySource::Path))
    );
    std::fs::remove_file(install.join("se"))?;

    // Nor is a sibling that cannot execute.
    std::fs::write(install.join("se"), b"not runnable")?;
    std::fs::set_permissions(install.join("se"), std::fs::Permissions::from_mode(0o600))?;
    assert_eq!(
        located(&grapt, Some(&path))?,
        Some((on_path.clone(), BinarySource::Path))
    );

    // A regular, singly linked, executable sibling wins over PATH.
    std::fs::set_permissions(install.join("se"), std::fs::Permissions::from_mode(0o700))?;
    assert_eq!(
        located(&grapt, Some(&path))?,
        Some((install.join("se"), BinarySource::Sibling))
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn path_search_skips_relative_and_non_executable_entries() -> Result {
    let root = ScratchDir::new("se-path")?;
    let blocked = root.join("blocked");
    let usable = root.join("usable");
    std::fs::create_dir(&blocked)?;
    std::fs::create_dir(&usable)?;
    std::fs::write(blocked.join("se"), b"no")?;
    std::fs::set_permissions(blocked.join("se"), std::fs::Permissions::from_mode(0o600))?;
    let expected = fake(&usable, "exit 0")?;
    let search = std::env::join_paths([Path::new("relative"), &blocked, &usable])?;
    assert_eq!(on_path(&search), Some(expected));
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_running_report_is_ready_and_runs_up_json_with_closed_stdin() -> Result {
    let root = ScratchDir::new("se-ready")?;
    // `cat` would block forever on an inherited terminal; null stdin ends it.
    let se = fake(&root, &format!("cat >/dev/null\nprintf '%s' '{RUNNING}'"))?;
    let status = run_up(&path_binary(se.clone()), Duration::from_secs(10)).await;
    assert_eq!(
        status,
        StateEngineRuntimeStatus::Ready(ReadyRuntime {
            binary: path_binary(se),
            pid: 4242,
            generation: 7,
            endpoint: "fixture-endpoint".to_owned(),
        })
    );
    assert_eq!(status.notice(), None);
    assert!(calls(&root)?.iter().all(|call| call == "up --json"));
    Ok(())
}

/// Whether a refusal is the one a case expects.
#[cfg(unix)]
type Expected = fn(&Unavailable) -> bool;

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn failures_are_unavailable_with_a_helpful_notice() -> Result {
    let root = ScratchDir::new("se-failures")?;
    let cases: [(&str, &str, Expected); 5] = [
        (
            "nonzero",
            "echo 'home is locked by another owner' >&2\nexit 3",
            |reason| {
                matches!(reason, Unavailable::Failed { code: Some(3), stderr, .. }
                    if stderr.contains("home is locked"))
            },
        ),
        (
            "malformed",
            "echo 'not json'",
            |reason| matches!(reason, Unavailable::Unrecognized { detail, .. } if detail.contains("not JSON")),
        ),
        (
            "schema",
            r#"echo '{"schema":"se.other/v1","state":"running"}'"#,
            |reason| matches!(reason, Unavailable::Unrecognized { detail, .. } if detail.contains("schema")),
        ),
        (
            "stopped",
            r#"echo '{"schema":"se.runtime-start/v1","state":"stopped"}'"#,
            |reason| matches!(reason, Unavailable::Unrecognized { detail, .. } if detail.contains("running")),
        ),
        (
            "incomplete",
            r#"echo '{"schema":"se.runtime-start/v1","state":"running","generation":1}'"#,
            |reason| matches!(reason, Unavailable::Unrecognized { detail, .. } if detail.contains("lacks")),
        ),
    ];
    for (name, body, expected) in cases {
        let directory = root.join(name);
        std::fs::create_dir(&directory)?;
        let status = run_up(
            &path_binary(fake(&directory, body)?),
            Duration::from_secs(10),
        )
        .await;
        let StateEngineRuntimeStatus::Unavailable(reason) = &status else {
            return Err(format!("{name}: expected unavailable, got {status:?}").into());
        };
        assert!(expected(reason), "{name}: {reason:?}");
        let notice = status.notice().ok_or("a failed start has a notice")?;
        assert!(notice.starts_with("grapt: StateEngine"), "{notice}");
        assert!(notice.contains("se "), "{name} names a recovery: {notice}");
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_start_times_out_without_being_killed() -> Result {
    let root = ScratchDir::new("se-slow")?;
    let finished = root.join("finished");
    // Print the JSON report before touching the marker so a dropped pipe
    // (SIGPIPE/EPIPE) on timeout would kill the script before the marker lands.
    let se = fake(
        &root,
        &format!(
            "sleep 1\nprintf '%s' '{RUNNING}'\ntouch '{}'",
            finished.display()
        ),
    )?;
    let status = run_up(&path_binary(se), Duration::from_millis(100)).await;
    assert!(
        matches!(
            status,
            StateEngineRuntimeStatus::Unavailable(Unavailable::TimedOut { .. })
        ),
        "{status:?}"
    );
    // The abandoned `se up` keeps running so a host mid-start is not stranded.
    for _ in 0..100 {
        if finished.exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("the timed-out se up was stopped instead of left to finish".into())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn oversized_output_is_bounded_and_refused() -> Result {
    let root = ScratchDir::new("se-flood")?;
    let se = fake(&root, "head -c 1048576 /dev/zero | tr '\\0' 'x'")?;
    let status = run_up(&path_binary(se), Duration::from_secs(10)).await;
    assert!(
        matches!(&status, StateEngineRuntimeStatus::Unavailable(Unavailable::Unrecognized { detail, .. })
            if detail.contains("bound")),
        "{status:?}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_callers_converge_on_one_se_up() -> Result {
    let root = ScratchDir::new("se-converge")?;
    let install = root.join("install");
    std::fs::create_dir(&install)?;
    let grapt = install.join("grapt");
    std::fs::write(&grapt, b"grapt")?;
    fake(&install, &format!("sleep 0.2\nprintf '%s' '{RUNNING}'"))?;
    let cell = std::sync::Arc::new(OnceCell::new());
    let mut callers = Vec::new();
    for _ in 0..8 {
        let cell = std::sync::Arc::clone(&cell);
        let launch = launch(&grapt, None);
        callers.push(tokio::spawn(async move { converge(&cell, launch).await }));
    }
    for caller in callers {
        let status = caller.await?;
        assert!(
            matches!(&status, StateEngineRuntimeStatus::Ready(ready)
                if ready.binary.source == BinarySource::Sibling && ready.pid == 4242),
            "{status:?}"
        );
    }
    assert_eq!(calls(&install)?, ["up --json"]);
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn disabled_and_absent_never_spawn_and_stay_silent() -> Result {
    let root = ScratchDir::new("se-disabled")?;
    let grapt = root.join("grapt");
    std::fs::write(&grapt, b"grapt")?;
    fake(&root, &format!("printf '%s' '{RUNNING}'"))?;
    for disabled in [DisabledBy::Variable, DisabledBy::DevelopmentBuild] {
        let status = start_host(Launch {
            disabled: Some(disabled),
            ..launch(&grapt, None)
        })
        .await;
        assert_eq!(status, StateEngineRuntimeStatus::Disabled(disabled));
        assert_eq!(status.notice(), None);
    }
    assert!(calls(&root)?.is_empty(), "a disabled start spawned se");

    let empty = root.join("empty");
    std::fs::create_dir(&empty)?;
    let lonely = empty.join("grapt");
    std::fs::write(&lonely, b"grapt")?;
    let status = start_host(launch(&lonely, Some(&empty))).await;
    assert_eq!(
        status,
        StateEngineRuntimeStatus::Unavailable(Unavailable::NotInstalled)
    );
    assert_eq!(
        status.notice(),
        None,
        "an absent StateEngine is not an error"
    );
    Ok(())
}

#[test]
fn this_test_build_never_starts_a_host_without_opting_in() {
    // The interface's own harnesses run debug builds of grapt; this is the
    // guard that keeps them from starting a host on the developer's machine.
    let launch = Launch::current();
    if std::env::var_os(DISABLE_VARIABLE).is_some() {
        assert_eq!(launch.disabled, Some(DisabledBy::Variable));
    } else if std::env::var_os(ENABLE_VARIABLE).as_deref() != Some(OsStr::new("1")) {
        assert_eq!(launch.disabled, Some(DisabledBy::DevelopmentBuild));
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_detached_descendant_holding_stdio_does_not_time_out_a_ready_start() -> Result {
    let root = ScratchDir::new("se-detached-stdio")?;
    // Simulate a daemon forked by `se up` that keeps stdout/stderr open
    // past the start allowance while `se up` itself prints the report and exits.
    let se = fake(
        &root,
        &format!("printf '%s' '{RUNNING}'\n(sleep 3) &\nexit 0"),
    )?;
    let status = run_up(&path_binary(se.clone()), Duration::from_millis(1500)).await;
    assert_eq!(
        status,
        StateEngineRuntimeStatus::Ready(ReadyRuntime {
            binary: path_binary(se),
            pid: 4242,
            generation: 7,
            endpoint: "fixture-endpoint".to_owned(),
        })
    );
    Ok(())
}

#[test]
fn cross_platform_sibling_accepts_single_link_and_refuses_hardlink() -> Result {
    let root = ScratchDir::new("se-sibling-xplat")?;
    let install = root.join("install");
    let alias_dir = root.join("alias");
    std::fs::create_dir(&install)?;
    std::fs::create_dir(&alias_dir)?;
    let grapt = install.join(if cfg!(windows) { "grapt.exe" } else { "grapt" });
    std::fs::write(&grapt, b"grapt")?;
    let se = install.join(command_name());
    std::fs::write(&se, b"se")?;
    #[cfg(unix)]
    std::fs::set_permissions(&se, std::fs::Permissions::from_mode(0o700))?;

    assert_eq!(
        located(&grapt, None)?,
        Some((se.clone(), BinarySource::Sibling))
    );

    // Hard-linking increases link count to 2 -> refused on both Unix and Windows.
    std::fs::hard_link(&se, alias_dir.join(command_name()))?;
    assert_eq!(located(&grapt, None)?, None);
    Ok(())
}

#[test]
fn ready_parser_validates_schema_fields_and_truncation() {
    let bin = path_binary(PathBuf::from("/workspace/se"));
    assert!(matches!(
        ready(bin.clone(), RUNNING.as_bytes(), false),
        StateEngineRuntimeStatus::Ready(ReadyRuntime {
            pid: 4242,
            generation: 7,
            ..
        })
    ));
    assert!(matches!(
        ready(bin.clone(), RUNNING.as_bytes(), true),
        StateEngineRuntimeStatus::Unavailable(Unavailable::Unrecognized { detail, .. })
            if detail.contains("bound")
    ));
    assert!(matches!(
        ready(bin, b"{}", false),
        StateEngineRuntimeStatus::Unavailable(Unavailable::Unrecognized { detail, .. })
            if detail.contains("schema")
    ));
}

#[cfg(unix)]
/// Query `se`, retrying only a spawn refused while another test thread's
/// fork briefly held the freshly written script open (`ETXTBSY`).
async fn run_query(
    se: &Path,
    arguments: &[&str],
    allowance: Duration,
) -> std::result::Result<serde_json::Value, QueryError> {
    let mut result = query(se, arguments, allowance).await;
    for _ in 0..20 {
        if !matches!(result, Err(QueryError::Spawn(_))) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        result = query(se, arguments, allowance).await;
    }
    result
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn queries_decode_reports_and_refuse_failures_without_hanging() -> Result {
    let root = ScratchDir::new("se-query")?;
    let cases: [(
        &str,
        &str,
        std::result::Result<serde_json::Value, QueryError>,
    ); 4] = [
        (
            "ok",
            r#"cat >/dev/null; echo '{"schema":"se.status/v1"}'"#,
            Ok(serde_json::json!({"schema": "se.status/v1"})),
        ),
        (
            "failed",
            "echo 'no such project' >&2; exit 4",
            Err(QueryError::Failed {
                code: Some(4),
                stderr: "no such project\n".to_owned(),
            }),
        ),
        ("malformed", "echo 'not json'", Err(QueryError::Malformed)),
        (
            "flood",
            "head -c 2000000 /dev/zero | tr '\\0' 'x'",
            Err(QueryError::Unbounded),
        ),
    ];
    for (name, body, expected) in cases {
        let directory = root.join(name);
        std::fs::create_dir(&directory)?;
        let se = fake(&directory, body)?;
        let result = run_query(&se, &["status", "--all", "--json"], Duration::from_secs(10)).await;
        assert_eq!(result, expected, "{name}");
        assert_eq!(calls(&directory)?, ["status --all --json"], "{name}");
    }
    let directory = root.join("slow");
    std::fs::create_dir(&directory)?;
    let se = fake(&directory, "sleep 30")?;
    let result = run_query(&se, &["status", "--json"], Duration::from_millis(200)).await;
    assert_eq!(
        result,
        Err(QueryError::TimedOut(Duration::from_millis(200)))
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn message_text_goes_on_stdin_exactly_and_oversized_text_never_spawns() -> Result {
    let root = ScratchDir::new("se-stdin")?;
    let body = root.join("body");
    let se = fake(
        &root,
        &format!("cat > '{}'; echo '{{\"ok\":true}}'", body.display()),
    )?;
    let text = "line one\n--project evil\n- \u{1F600}";
    let mut result = query_with_stdin(
        &se,
        &["msg", "send", "-"],
        text.as_bytes(),
        Duration::from_secs(10),
    )
    .await;
    for _ in 0..20 {
        if !matches!(result, Err(QueryError::Spawn(_))) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        result = query_with_stdin(
            &se,
            &["msg", "send", "-"],
            text.as_bytes(),
            Duration::from_secs(10),
        )
        .await;
    }
    assert_eq!(result, Ok(serde_json::json!({"ok": true})));
    assert_eq!(std::fs::read_to_string(&body)?, text);
    assert_eq!(calls(&root)?, ["msg send -"]);

    let oversized = vec![b'x'; INPUT_BYTES + 1];
    let refused = query_with_stdin(
        &se,
        &["msg", "send", "-"],
        &oversized,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(refused, Err(QueryError::InputTooLarge));
    assert_eq!(calls(&root)?.len(), 1, "oversized text never reached se");
    Ok(())
}
