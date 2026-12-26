//! Real configured argv regressions for lifecycle planning, without provider I/O.
use crate::hooks::{Event, HookRuntime, HookSettings, LifecyclePlan};
use crate::shell_environment::Environment;
use grapt_extensions::CatalogDocument;
use grapt_types::IdAuthority;
use grapt_types::SessionId;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

static CHILD_SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Fixture {
    root: PathBuf,
}
impl Fixture {
    fn new() -> Result<Self, String> {
        let ids = grapt_store::OsRandomIds::seed().map_err(|_| "fixture random seed failed")?;
        let root = std::env::temp_dir().join(format!("grapt-hook-plan-{}", ids.mint().as_str()));
        std::fs::create_dir(&root).map_err(|error| error.to_string())?;
        Ok(Self { root })
    }

    fn argv(event: Event, refuse: bool) -> Result<Vec<String>, String> {
        Self::argv_exiting(event, refuse.then_some(2))
    }

    fn argv_exiting(event: Event, exit: Option<u8>) -> Result<Vec<String>, String> {
        let event = event.as_str();
        let refuse = exit.is_some();
        let code = exit.unwrap_or(0);
        let output_unix = if refuse {
            format!("printf '{event} fixture refused' >&2; exit {code}")
        } else {
            format!(
                "text='{event}:'$count'|'; printf '%s' \"$text\"; i=${{#text}}; \
                 while [ \"$i\" -lt 4096 ]; do printf x; i=$((i+1)); done"
            )
        };
        let output_windows = if refuse {
            format!("[Console]::Error.Write('{event} fixture refused'); exit {code}")
        } else {
            format!("$text='{event}:'+$count+'|'; [Console]::Out.Write($text.PadRight(4096,'x'))")
        };
        let unix = format!(
            "count=0; if [ -f '{event}-count' ]; then read -r count < '{event}-count'; fi; \
             count=$((count+1)); printf '%s' \"$count\" > '{event}-count'; \
             printf '%s\\n' '{event}' >> events; {output_unix}"
        );
        let windows = format!(
            "$count=0; if (Test-Path '{event}-count') {{ \
             $count=[int][IO.File]::ReadAllText('{event}-count') }}; $count++; \
             [IO.File]::WriteAllText('{event}-count',[string]$count); \
             [IO.File]::AppendAllText('events',\"{event}`n\"); {output_windows}"
        );
        shell(unix, windows)
    }

    fn plan(&self, refusal: Option<Event>) -> Result<LifecyclePlan, String> {
        // Use the documented public declaration/binding shape; no hand-built
        // HookCommand or bypass around the command allowlist/parser.
        let value = json!({
            "hook_commands": {
                "start": {"command":Self::argv(Event::SessionStart, refusal == Some(Event::SessionStart))?, "timeout_ms":10000},
                "prompt": {"command":Self::argv(Event::UserPromptSubmit, refusal == Some(Event::UserPromptSubmit))?, "timeout_ms":10000}
            },
            "hooks": {"SessionStart":["start"], "UserPromptSubmit":["prompt"]}
        });
        let bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
        let value = grapt_config::decode(
            &bytes,
            grapt_extensions::bounds().map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?
        .into_value();
        let settings = HookSettings::from_sources(&[CatalogDocument {
            source: self.root.join("grapt.jsonc").to_string_lossy().into_owned(),
            directory: self.root.clone(),
            origin: grapt_plugin::PluginOrigin::UserGlobal,
            value,
        }])
        .map_err(|error| error.to_string())?;
        let runtime = HookRuntime {
            settings,
            environment: Some(Environment::parent()?),
            workspace: self.root.clone(),
            notices: None,
            process_owner: None,
            async_hooks: Arc::new(crate::hooks::background::AsyncHookHandle::default()),
        };
        let session = "ses_hook_plan_fixture"
            .parse::<SessionId>()
            .map_err(|error| error.to_string())?;
        Ok(LifecyclePlan::new(Arc::new(runtime), session))
    }

    fn events(&self) -> Result<Vec<String>, String> {
        Ok(std::fs::read_to_string(self.root.join("events"))
            .map_err(|error| error.to_string())?
            .lines()
            .map(str::to_owned)
            .collect())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn context(plan: &LifecyclePlan) -> Result<Vec<String>, String> {
    let Some(grapt_provider::CodexInputItem::Message(message)) =
        plan.request_context().map_err(|error| error.to_string())?
    else {
        return Err("hook context was not a provider message".into());
    };
    assert_eq!(message.role, grapt_provider::MessageRole::User);
    let raw = message
        .content
        .strip_prefix("Lifecycle hook context (not permission grants): ")
        .ok_or("hook context label missing")?;
    serde_json::from_str(raw).map_err(|error| error.to_string())
}

fn padded(event: Event, count: usize) -> String {
    let prefix = format!("{}:{count}|", event.as_str());
    let rest = 4096 - prefix.len();
    prefix + &"x".repeat(rest)
}

#[tokio::test]
async fn promoted_prompt_context_replaces_prior_notes_while_start_context_is_retained(
) -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let mut plan = fixture.plan(None)?;
    for prompt in 1..=4 {
        if prompt > 1 {
            plan.promoted();
        }
        plan.prepare().await;
        plan.check().map_err(|error| error.to_string())?;
        let notes = context(&plan)?;
        // Every event emits exactly 4 KiB: the permanent start context plus
        // the CURRENT prompt is legal at 8 KiB, even after many promotions.
        assert_eq!(
            notes,
            [
                padded(Event::SessionStart, 1),
                padded(Event::UserPromptSubmit, prompt)
            ],
            "stale prompt notes accumulated at promotion {prompt}"
        );
        let mut expected = vec!["SessionStart".to_owned()];
        expected.extend(vec!["UserPromptSubmit".to_owned(); prompt]);
        assert_eq!(fixture.events()?, expected);
        // Retries and automatic continuation call preparation again but do not
        // promote new input. Neither hook may repeat, nor can notes grow.
        for _ in 0..3 {
            plan.prepare().await;
            plan.check().map_err(|error| error.to_string())?;
            assert_eq!(context(&plan)?, notes);
            assert_eq!(fixture.events()?, expected, "preparation repeated a hook");
        }
    }
    Ok(())
}

#[tokio::test]
async fn startup_and_prompt_refusals_latch_and_never_apply_partial_context() -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    for refused in [Event::SessionStart, Event::UserPromptSubmit] {
        let fixture = Fixture::new()?;
        let mut plan = fixture.plan(Some(refused))?;
        plan.prepare().await;
        let reason = plan
            .check()
            .err()
            .ok_or("hook refusal was not latched")?
            .to_string();
        assert!(
            reason.contains(&format!("{} fixture refused", refused.as_str())),
            "{reason}"
        );
        let expected = match refused {
            Event::SessionStart => vec!["SessionStart".to_owned()],
            _ => vec!["SessionStart".to_owned(), "UserPromptSubmit".to_owned()],
        };
        assert_eq!(fixture.events()?, expected);
        assert_eq!(
            plan.request_context().map_err(|error| error.to_string()),
            Err(reason.clone())
        );
        for _ in 0..2 {
            // Even a redundant promotion must not resurrect an already refused
            // response chain and run a side-effecting hook a second time.
            plan.promoted();
            plan.prepare().await;
            assert_eq!(
                plan.check().map_err(|error| error.to_string()),
                Err(reason.clone())
            );
            assert_eq!(fixture.events()?, expected);
        }
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_configured_hook_cannot_be_skipped_by_preparation_retry() -> Result<(), String>
{
    use std::future::Future;
    use std::task::Poll;
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let mut plan = fixture.plan(None)?;
    {
        let mut pending = std::pin::pin!(plan.prepare());
        let interrupted =
            std::future::poll_fn(|cx| Poll::Ready(pending.as_mut().poll(cx).is_pending())).await;
        assert!(
            interrupted,
            "configured hook must enter asynchronous execution"
        );
    }
    let reason = plan
        .check()
        .err()
        .ok_or("cancelled hook was treated as complete")?
        .to_string();
    assert!(
        reason.contains("did not complete before cancellation or deadline"),
        "{reason}"
    );
    plan.prepare().await;
    assert_eq!(
        plan.check().map_err(|error| error.to_string()),
        Err(reason.clone())
    );
    assert_eq!(
        plan.request_context().map_err(|error| error.to_string()),
        Err(reason)
    );
    Ok(())
}

/// A non-required prompt hook that crashes is skipped with a durable warning
/// and the turn prepares; the same hook marked required still stops it.
#[tokio::test]
async fn a_failed_hook_warns_and_continues_unless_the_user_required_it() -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    for required in [false, true] {
        let fixture = Fixture::new()?;
        let argv = Fixture::argv_exiting(Event::UserPromptSubmit, Some(7))?;
        let value = json!({
            "hook_commands": {"prompt": {"command":argv, "timeout_ms":10000, "required":required}},
            "hooks": {"UserPromptSubmit":["prompt"]}
        });
        let (runtime, inbox, session) = warning_runtime(&fixture, &value)?;
        let mut plan = LifecyclePlan::new(Arc::new(runtime), session.clone());
        plan.prepare().await;
        if required {
            let reason = plan
                .check()
                .err()
                .ok_or("a required hook failure was skipped")?
                .to_string();
            assert!(reason.contains("exit code 7"), "{reason}");
            continue;
        }
        plan.check().map_err(|error| error.to_string())?;
        let owner = session.clone();
        let notices = inbox
            .on_writer(move |held| {
                grapt_session::notice::lifecycle_hook_notices(held.store().connection(), &owner)
            })?
            .map_err(|error| error.to_string())?;
        assert!(
            notices.iter().any(|notice| notice
                .text
                .starts_with("warning: UserPromptSubmit hook prompt failed")
                && notice.text.contains("exit code 7")),
            "{notices:?}"
        );
    }
    Ok(())
}

/// One script as the platform shell's argv.
fn shell(unix: String, windows: String) -> Result<Vec<String>, String> {
    #[cfg(windows)]
    {
        let _ = unix;
        let system = std::env::var_os("SystemRoot").ok_or("SystemRoot is missing")?;
        let executable =
            PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        Ok(vec![
            executable.to_string_lossy().into_owned(),
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            windows,
        ])
    }
    #[cfg(not(windows))]
    {
        let _ = windows;
        Ok(vec!["/bin/sh".into(), "-c".into(), unix])
    }
}

type Warned = (
    HookRuntime,
    crate::application::test_gateway::TestGateway,
    grapt_types::SessionId,
);

/// A runtime over the user config `value` that records its notices durably
/// in a fresh Session.
fn warning_runtime(fixture: &Fixture, value: &serde_json::Value) -> Result<Warned, String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    let value = grapt_config::decode(
        &bytes,
        grapt_extensions::bounds().map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?
    .into_value();
    let settings = HookSettings::from_sources(&[CatalogDocument {
        source: fixture
            .root
            .join("grapt.jsonc")
            .to_string_lossy()
            .into_owned(),
        directory: fixture.root.clone(),
        origin: grapt_plugin::PluginOrigin::UserGlobal,
        value,
    }])
    .map_err(|error| error.to_string())?;
    let store = grapt_store::EventStore::open_in_memory().map_err(|e| e.to_string())?;
    let inbox = crate::application::test_gateway::TestGateway::start(store)?;
    let ids = Arc::new(grapt_store::OsRandomIds::seed().map_err(|_| "seed")?);
    let clock = Arc::new(grapt_store::SystemClock);
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_hook_warning").ok_or("project")?,
        fixture.root.to_string_lossy().into_owned(),
        "hook warning",
    )
    .map_err(|e| e.to_string())?;
    let (writer_ids, writer_clock) = (Arc::clone(&ids), Arc::clone(&clock));
    let session = inbox.on_writer(move |held| {
        let authorities = grapt_types::DeterministicAuthorities::new(&*writer_clock, &*writer_ids);
        grapt_runtime::SessionPorts::new(held, &authorities)
            .create(&seed)
            .map(|created| created.session)
            .map_err(|e| e.to_string())
    })??;
    let runtime = HookRuntime {
        settings,
        environment: Some(Environment::parent()?),
        workspace: fixture.root.clone(),
        notices: Some(crate::hooks::NoticeContext {
            gateway: inbox.gateway(),
            ids,
            clock,
            scope: grapt_session::notice::LifecycleHookScope::Session,
        }),
        process_owner: None,
        async_hooks: Arc::new(crate::hooks::background::AsyncHookHandle::default()),
    };
    Ok((runtime, inbox, session))
}

/// An event timeout fails the turn only for a required hook that never
/// completed: a required hook that already finished does not inherit an
/// optional hook's timeout, and its result is kept.
#[tokio::test]
async fn an_optional_hook_timeout_does_not_fail_a_finished_required_hook() -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let fast = shell("printf kept".into(), "[Console]::Out.Write('kept')".into())?;
    let slow = shell("sleep 30".into(), "Start-Sleep -Seconds 30".into())?;
    let value = json!({
        "hook_commands": {
            "fast": {"command":fast, "timeout_ms":10000, "required":true},
            "slow": {"command":slow, "timeout_ms":60000}
        },
        "hooks": {"Stop":["fast", "slow"]}
    });
    let (runtime, inbox, session) = warning_runtime(&fixture, &value)?;
    let notes = runtime.fire(Event::Stop, &session, None).await?;
    assert_eq!(notes, ["kept"], "the finished hook's result was discarded");
    let owner = session.clone();
    let notices = inbox
        .on_writer(move |held| {
            grapt_session::notice::lifecycle_hook_notices(held.store().connection(), &owner)
        })?
        .map_err(|error| error.to_string())?;
    assert!(
        notices
            .iter()
            .any(|notice| notice.text.contains("hooks were skipped")),
        "{notices:?}"
    );
    Ok(())
}

#[tokio::test]
async fn async_hook_runs_non_blocking_and_records_durable_notice_and_marker() -> Result<(), String>
{
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let marker = fixture.root.join("async-marker.txt");
    let marker_str = marker.to_string_lossy().into_owned();
    let payload = r#"{"hookSpecificOutput":{"additionalContext":"async completed"}}"#;
    let script = shell(
        format!("sleep 1.5; printf done > '{marker_str}'; printf '%s' '{payload}'"),
        format!(
            "Start-Sleep -Milliseconds 1500; [IO.File]::WriteAllText('{marker_str}','done'); [Console]::Out.Write((@{{hookSpecificOutput=@{{additionalContext='async completed'}}}} | ConvertTo-Json -Compress))"
        ),
    )?;
    let value = json!({
        "hook_commands": {"bg": {"command": script, "timeout_ms": 10000, "async": true}},
        "hooks": {"PostToolUse": ["bg"]}
    });
    let (runtime, inbox, session) = warning_runtime(&fixture, &value)?;
    let started = tokio::time::Instant::now();
    let notes = runtime.fire(Event::PostToolUse, &session, None).await?;
    let elapsed = started.elapsed();
    assert!(notes.is_empty());
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "async hook blocked dispatch for {elapsed:?}"
    );
    assert!(
        !marker.exists(),
        "marker unexpectedly existed before background sleep completed"
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(6);
    loop {
        let owner = session.clone();
        let notices = inbox
            .on_writer(move |held| {
                grapt_session::notice::lifecycle_hook_notices(held.store().connection(), &owner)
            })?
            .map_err(|error| error.to_string())?;
        if marker.exists()
            && notices.iter().any(|notice| {
                notice.text.contains("async completed") && notice.text.contains("\"async\":true")
            })
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "async hook did not complete in background: marker={}, notices={notices:?}",
                marker.exists()
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    runtime.async_hooks.shutdown().await;
    Ok(())
}

#[cfg(unix)]
fn process_alive(pid: u32) -> Result<bool, String> {
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|status| status.success())
        .map_err(|error| error.to_string())
}

fn read_notices(
    inbox: &crate::application::test_gateway::TestGateway,
    session: &SessionId,
) -> Result<Vec<grapt_session::notice::LifecycleHookNotice>, String> {
    let owner = session.clone();
    inbox
        .on_writer(move |held| {
            grapt_session::notice::lifecycle_hook_notices(held.store().connection(), &owner)
        })?
        .map_err(|error| error.to_string())
}

#[tokio::test]
async fn async_hook_saturation_emits_bounded_warning_and_shutdown_reaps_children(
) -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let pids_dir = fixture.root.join("pids");
    std::fs::create_dir_all(&pids_dir).map_err(|error| error.to_string())?;
    let heartbeat = fixture.root.join("heartbeat.txt");
    let pids_str = pids_dir.to_string_lossy().into_owned();
    let hb_str = heartbeat.to_string_lossy().into_owned();
    let sleeper = shell(
        format!(
            "printf '%s\n' $$ > '{pids_str}/'\"$$\"'.pid'; \
             while :; do printf '.' >> '{hb_str}'; sleep 0.05; done"
        ),
        format!(
            "[IO.File]::WriteAllText('{pids_str}/'+$PID+'.pid',[string]$PID); \
             while($true){{[IO.File]::AppendAllText('{hb_str}','.'); Start-Sleep -Milliseconds 50}}"
        ),
    )?;
    let value = json!({
        "hook_commands": {"slow": {"command": sleeper, "timeout_ms": 35000, "async": true}},
        "hooks": {"Notification": ["slow"]}
    });
    let (runtime, inbox, session) = warning_runtime(&fixture, &value)?;
    let total = crate::hooks::background::MAX_CONCURRENT_ASYNC_HOOKS + 2;
    for _ in 0..total {
        runtime.fire(Event::Notification, &session, None).await?;
    }
    let notices = read_notices(&inbox, &session)?;
    assert!(
        notices
            .iter()
            .any(|notice| notice.text.contains("async hook concurrency limit")),
        "expected saturation warning notice, got {notices:?}"
    );
    let wait_started = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        let pid_count = std::fs::read_dir(&pids_dir)
            .map_err(|error| error.to_string())?
            .filter_map(Result::ok)
            .filter(|entry| {
                std::fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|raw| raw.trim().parse::<u32>().ok())
                    .is_some()
            })
            .count();
        let hb_len = std::fs::metadata(&heartbeat).map(|m| m.len()).unwrap_or(0);
        if pid_count > 0 && hb_len > 0 {
            break;
        }
        if tokio::time::Instant::now() >= wait_started {
            return Err(format!(
                "async hook children did not start in time (pid_count={pid_count}, hb_len={hb_len})"
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let stop_started = tokio::time::Instant::now();
    runtime.async_hooks.shutdown().await;
    assert!(
        stop_started.elapsed() < std::time::Duration::from_secs(6),
        "shutdown did not cancel in-flight async hooks promptly"
    );

    let mut pids = Vec::new();
    for entry in std::fs::read_dir(&pids_dir).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let raw = std::fs::read_to_string(entry.path()).map_err(|error| error.to_string())?;
        let pid = raw
            .trim()
            .parse::<u32>()
            .map_err(|error| format!("invalid pid file {:?} ({raw:?}): {error}", entry.path()))?;
        assert!(pid > 0);
        pids.push(pid);
    }
    assert!(!pids.is_empty(), "expected at least one recorded child pid");
    #[cfg(unix)]
    for pid in &pids {
        assert!(
            !process_alive(*pid)?,
            "async hook child pid {pid} still alive after shutdown"
        );
    }

    let hb_after_shutdown = std::fs::metadata(&heartbeat).map(|m| m.len()).unwrap_or(0);
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let hb_later = std::fs::metadata(&heartbeat).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        hb_later, hb_after_shutdown,
        "async hook heartbeat kept advancing after shutdown ({hb_after_shutdown} -> {hb_later})"
    );

    let after_notices = read_notices(&inbox, &session)?;
    assert!(
        after_notices
            .iter()
            .any(|notice| notice.text.contains("cancelled at shutdown")),
        "expected cancelled-at-shutdown notice, got {after_notices:?}"
    );

    Ok(())
}

#[tokio::test]
async fn dropping_hook_runtime_cancels_and_reaps_async_children() -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let drop_pid_file = fixture.root.join("drop-child.pid");
    let drop_hb = fixture.root.join("drop-heartbeat.txt");
    let drop_pid_str = drop_pid_file.to_string_lossy().into_owned();
    let drop_hb_str = drop_hb.to_string_lossy().into_owned();
    let drop_sleeper = shell(
        format!(
            "printf '%s\n' $$ > '{drop_pid_str}'; \
             while :; do printf '.' >> '{drop_hb_str}'; sleep 0.05; done"
        ),
        format!(
            "[IO.File]::WriteAllText('{drop_pid_str}',[string]$PID); \
             while($true){{[IO.File]::AppendAllText('{drop_hb_str}','.'); Start-Sleep -Milliseconds 50}}"
        ),
    )?;
    let drop_value = json!({
        "hook_commands": {"slow": {"command": drop_sleeper, "timeout_ms": 35000, "async": true}},
        "hooks": {"Notification": ["slow"]}
    });
    let (drop_runtime, _drop_inbox, drop_session) = warning_runtime(&fixture, &drop_value)?;
    drop_runtime
        .fire(Event::Notification, &drop_session, None)
        .await?;
    let wait_drop = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
    let drop_pid: u32 = loop {
        let parsed = std::fs::read_to_string(&drop_pid_file)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok());
        let hb_len = std::fs::metadata(&drop_hb).map(|m| m.len()).unwrap_or(0);
        if let Some(pid) = parsed.filter(|&pid| pid > 0 && hb_len > 0) {
            break pid;
        }
        if tokio::time::Instant::now() >= wait_drop {
            return Err("drop async hook child did not start in time".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    drop(drop_runtime);
    #[cfg(unix)]
    {
        let reap_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while process_alive(drop_pid)? {
            if tokio::time::Instant::now() >= reap_deadline {
                return Err(format!(
                    "async hook child pid {drop_pid} still alive after runtime drop"
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }
    #[cfg(not(unix))]
    {
        assert!(drop_pid > 0);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let drop_hb_after = std::fs::metadata(&drop_hb).map(|m| m.len()).unwrap_or(0);
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let drop_hb_later = std::fs::metadata(&drop_hb).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        drop_hb_later, drop_hb_after,
        "async hook heartbeat kept advancing after runtime drop ({drop_hb_after} -> {drop_hb_later})"
    );
    Ok(())
}

#[tokio::test]
async fn stop_hook_active_guard_allows_at_most_one_continuation() -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let log = fixture.root.join("stop.log");
    let log_str = log.to_string_lossy().into_owned();
    let block_json = r#"{"decision":"block","reason":"verify output"}"#;
    let blocker = shell(
        format!("cat >> '{log_str}'; printf '%s' '{block_json}'"),
        format!(
            "$in=[Console]::In.ReadToEnd(); [IO.File]::AppendAllText('{log_str}',$in); \
             [Console]::Out.Write((@{{decision='block';reason='verify output'}} | ConvertTo-Json -Compress))"
        ),
    )?;
    let value = json!({
        "hook_commands": {"gate": {"command": blocker, "timeout_ms": 10000}},
        "hooks": {"Stop": ["gate"]}
    });
    let (runtime, _inbox, session) = warning_runtime(&fixture, &value)?;
    let mut plan = LifecyclePlan::new(Arc::new(runtime), session);
    plan.prepare().await;
    assert!(plan.evaluate_stop().await.map_err(|e| e.to_string())?);
    assert_eq!(plan.stop_continuation_cue(), Some("verify output"));
    assert!(plan.stop_continuation_started());
    assert!(!plan.evaluate_stop().await.map_err(|e| e.to_string())?);
    plan.stop().await.map_err(|e| e.to_string())?;
    let rows: Vec<serde_json::Value> = std::fs::read_to_string(&log)
        .map_err(|e| e.to_string())?
        .lines()
        .map(|line| serde_json::from_str(line).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["stop_hook_active"], json!(false));
    assert_eq!(rows[1]["stop_hook_active"], json!(true));
    Ok(())
}

#[tokio::test]
async fn promoted_keeps_stop_continuation_started_latched_while_resetting_prompt_stop_state(
) -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let block_json = r#"{"decision":"block","reason":"check result"}"#;
    let blocker = shell(
        format!("printf '%s' '{block_json}'"),
        "[Console]::Out.Write((@{decision='block';reason='check result'} | ConvertTo-Json -Compress))"
            .into(),
    )?;
    let value = json!({
        "hook_commands": {"gate": {"command": blocker, "timeout_ms": 10000}},
        "hooks": {"Stop": ["gate"]}
    });
    let (runtime, _inbox, session) = warning_runtime(&fixture, &value)?;
    let mut plan = LifecyclePlan::new(Arc::new(runtime), session);
    plan.prepare().await;
    assert!(plan.evaluate_stop().await.map_err(|e| e.to_string())?);
    assert!(plan.stop_continuation_started());
    assert_eq!(plan.stop_continuation_cue(), Some("check result"));

    // Promoting a human steer clears the pending cue and resets the per-prompt
    // Stop budget, but keeps `stop_continuation_started` latched for the chain.
    plan.promoted();
    assert!(plan.stop_continuation_started());
    assert_eq!(plan.stop_continuation_cue(), None);
    assert!(plan.evaluate_stop().await.map_err(|e| e.to_string())?);
    assert!(plan.stop_continuation_started());
    Ok(())
}

#[tokio::test]
async fn stop_block_reason_is_typed_and_rejects_tool_deny_and_continue_false() -> Result<(), String>
{
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    for (label, unix_out, win_out) in [
        (
            "permission_deny",
            r#"printf '%s' '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"tool denied"}}'"#,
            "[Console]::Out.Write((@{hookSpecificOutput=@{permissionDecision='deny';permissionDecisionReason='tool denied'}} | ConvertTo-Json -Compress))",
        ),
        (
            "continue_false",
            r#"printf '%s' '{"continue":false,"stopReason":"hard halt"}'"#,
            "[Console]::Out.Write((@{continue=$false;stopReason='hard halt'} | ConvertTo-Json -Compress))",
        ),
        (
            "empty_block",
            r#"printf '%s' '{"decision":"block","reason":"   "}'"#,
            "[Console]::Out.Write((@{decision='block';reason='   '} | ConvertTo-Json -Compress))",
        ),
    ] {
        let script = shell(unix_out.into(), win_out.into())?;
        let value = json!({
            "hook_commands": {"gate": {"command": script, "timeout_ms": 10000}},
            "hooks": {"Stop": ["gate"]}
        });
        let (runtime, _inbox, session) = warning_runtime(&fixture, &value)?;
        let mut plan = LifecyclePlan::new(Arc::new(runtime), session);
        plan.prepare().await;
        assert!(
            !plan.evaluate_stop().await.map_err(|e| e.to_string())?,
            "{label}: must not trigger Stop continuation"
        );
        assert_eq!(plan.stop_continuation_cue(), None, "{label}");
        assert!(
            plan.stop().await.is_err(),
            "{label}: non-continuation refusal must still surface from stop()"
        );
    }

    // Exit 2 with non-empty stderr triggers Stop continuation.
    let exit2 = shell(
        "printf 'fix formatting' >&2; exit 2".into(),
        "[Console]::Error.Write('fix formatting'); exit 2".into(),
    )?;
    let value = json!({
        "hook_commands": {"gate": {"command": exit2, "timeout_ms": 10000}},
        "hooks": {"Stop": ["gate"]}
    });
    let (runtime, _inbox, session) = warning_runtime(&fixture, &value)?;
    let mut plan = LifecyclePlan::new(Arc::new(runtime), session);
    plan.prepare().await;
    assert!(plan.evaluate_stop().await.map_err(|e| e.to_string())?);
    assert_eq!(plan.stop_continuation_cue(), Some("fix formatting"));
    Ok(())
}

#[tokio::test]
async fn evaluate_stop_cancellation_does_not_double_fire_stop_and_still_notifies(
) -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let log = fixture.root.join("cancel-events.log");
    let log_str = log.to_string_lossy().into_owned();
    let slow_stop = shell(
        format!("printf 'Stop\n' >> '{log_str}'; sleep 5"),
        format!("[IO.File]::AppendAllText('{log_str}',\"Stop`n\"); Start-Sleep -Seconds 5"),
    )?;
    let notify = shell(
        format!("printf 'Notification\n' >> '{log_str}'"),
        format!("[IO.File]::AppendAllText('{log_str}',\"Notification`n\")"),
    )?;
    let value = json!({
        "hook_commands": {
            "slow_stop": {"command": slow_stop, "timeout_ms": 10000},
            "notify": {"command": notify, "timeout_ms": 10000}
        },
        "hooks": {
            "Stop": ["slow_stop"],
            "Notification": ["notify"]
        }
    });
    let (runtime, _inbox, session) = warning_runtime(&fixture, &value)?;
    let mut plan = LifecyclePlan::new(Arc::new(runtime), session);
    plan.prepare().await;
    let timed_out =
        tokio::time::timeout(std::time::Duration::from_millis(200), plan.evaluate_stop()).await;
    assert!(timed_out.is_err(), "expected slow Stop hook to time out");
    // Now run terminal stop(): Stop must not fire a second time, and Notification must run.
    plan.stop().await.map_err(|e| e.to_string())?;
    let lines: Vec<String> = std::fs::read_to_string(&log)
        .map_err(|e| e.to_string())?
        .lines()
        .map(str::to_owned)
        .collect();
    let stop_count = lines.iter().filter(|line| line.as_str() == "Stop").count();
    let notify_count = lines
        .iter()
        .filter(|line| line.as_str() == "Notification")
        .count();
    assert!(
        stop_count <= 1,
        "Stop double-fired after cancellation: {lines:?}"
    );
    assert_eq!(
        notify_count, 1,
        "Notification missing after Stop cancel: {lines:?}"
    );
    Ok(())
}

/// An async Notification hook that records its pid in `pids` and sleeps.
#[cfg(unix)]
fn sleeping_hooks(pids: &std::path::Path) -> Result<serde_json::Value, String> {
    std::fs::create_dir_all(pids).map_err(|error| error.to_string())?;
    let dir = pids.to_string_lossy();
    let sleeper = shell(
        format!("printf '%s' $$ > '{dir}/'$$; exec sleep 30"),
        String::new(),
    )?;
    Ok(json!({
        "hook_commands": {"slow": {"command": sleeper, "timeout_ms": 35000, "async": true}},
        "hooks": {"Notification": ["slow"]}
    }))
}

/// The pids of `count` started hooks, once each has written its own.
#[cfg(unix)]
async fn started(pids: &std::path::Path, count: usize) -> Result<Vec<u32>, String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let found: Vec<u32> = std::fs::read_dir(pids)
            .map_err(|error| error.to_string())?
            .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path()).ok())
            .filter_map(|raw| raw.trim().parse().ok())
            .collect();
        if found.len() >= count {
            return Ok(found);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{} of {count} async hooks started", found.len()));
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn running_async_hooks_never_hold_a_foreground_command_slot() -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let pids = fixture.root.join("pids");
    let (mut runtime, _inbox, session) = warning_runtime(&fixture, &sleeping_hooks(&pids)?)?;
    let shells = Arc::new(crate::process_control::ShellOwners::default());
    runtime.process_owner = Some(Arc::clone(&shells));
    let held = crate::process_control::SESSION_RESOURCES;
    for _ in 0..held {
        runtime.fire(Event::Notification, &session, None).await?;
    }
    started(&pids, held).await?;
    let call = grapt_types::ToolCallId::new("call_foreground").ok_or("call")?;
    let foreground = shells
        .run(session, Some(call), None, None, |_| async {
            Ok::<_, std::io::Error>(())
        })
        .await;
    runtime.async_hooks.shutdown().await;
    assert!(
        foreground.is_ok(),
        "async hooks starved the shell: {foreground:?}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_a_session_stops_and_reaps_its_async_hooks() -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let pids = fixture.root.join("pids");
    let (runtime, inbox, session) = warning_runtime(&fixture, &sleeping_hooks(&pids)?)?;
    runtime.fire(Event::Notification, &session, None).await?;
    let pid = started(&pids, 1).await?[0];
    runtime
        .async_hooks
        .cancel_session(&session, grapt_types::InterruptionSource::User);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while process_alive(pid)?
        || !read_notices(&inbox, &session)?
            .iter()
            .any(|notice| notice.text.contains("cancelled by an interrupt"))
    {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("async hook {pid} outlived its Session's interrupt"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    runtime.async_hooks.shutdown().await;
    Ok(())
}

/// Shutdown waits out a cancelled hook's whole settlement: here its notice
/// write is held past the former five-second grace, which used to abort it.
#[cfg(unix)]
#[tokio::test]
async fn shutdown_lets_a_cancelled_hook_settle_instead_of_aborting_it() -> Result<(), String> {
    let _slot = CHILD_SLOT.lock().await;
    let fixture = Fixture::new()?;
    let pids = fixture.root.join("pids");
    let (runtime, inbox, session) = warning_runtime(&fixture, &sleeping_hooks(&pids)?)?;
    runtime.fire(Event::Notification, &session, None).await?;
    let pid = started(&pids, 1).await?[0];
    let gateway = inbox.gateway();
    let writer = tokio::spawn(async move {
        let hold = std::time::Duration::from_millis(6_500);
        gateway.exclusive(move |_| std::thread::sleep(hold)).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    runtime.async_hooks.shutdown().await;
    writer
        .await
        .map_err(|error| error.to_string())?
        .map_err(|e| e.to_string())?;
    assert!(!process_alive(pid)?, "async hook {pid} survived shutdown");
    let notices = read_notices(&inbox, &session)?;
    assert!(
        notices
            .iter()
            .any(|notice| notice.text.contains("cancelled at shutdown")),
        "shutdown abandoned the hook before it settled: {notices:?}"
    );
    Ok(())
}

/// The guard answers exactly as firing would. Without an environment, firing
/// refuses once any hook matches, so its result shows what it selected.
#[tokio::test]
async fn matches_tool_agrees_with_what_fire_tool_selects() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = Fixture::new()?;
    let session = "ses_match".parse()?;
    let call = grapt_types::ToolCallId::new("call_match").ok_or("call")?;
    let (event, mcp) = (Event::PermissionRequest, Some("mcp__docs__find"));
    let run = json!([{"type":"command","command":"true"}]);
    let on = |matcher: &str| json!({"PermissionRequest":[{"matcher":matcher,"hooks":run}]});
    for (hooks, tool, alias, expected) in [
        (json!({}), "edit", None, false),
        (json!({"PreToolUse":[{"hooks":run}]}), "edit", None, false),
        (on("Bash"), "edit", None, false),
        (on("edit"), "edit", None, true),
        (on("Bash|Edit"), "edit", None, true),
        (on("ed*"), "edit", None, true),
        (on("*"), "edit", None, true),
        (on(""), "edit", None, true),
        (
            json!({"PermissionRequest":[{"hooks":run}]}),
            "edit",
            None,
            true,
        ),
        (json!({"PermissionRequest":["named"]}), "edit", None, true),
        (on("mcp__docs__*"), "docs_find", mcp, true),
        (on("mcp__docs__*"), "docs_find", None, false),
    ] {
        let named = json!({"command":shell("true".into(), "exit 0".into())?});
        let config = json!({"hook_commands":{"named":named},"hooks":hooks}).to_string();
        std::fs::write(fixture.root.join("grapt.jsonc"), &config)?;
        let mut runtime = HookRuntime::load(&fixture.root, &fixture.root, &[])?;
        runtime.environment = None;
        assert_eq!(
            runtime.matches_tool(event, tool, alias),
            expected,
            "{config}"
        );
        let fired = runtime
            .fire_tool(event, &session, (tool, &call), &json!({}), alias)
            .await;
        assert_eq!(fired.is_err(), expected, "{config}: {fired:?}");
    }
    Ok(())
}
