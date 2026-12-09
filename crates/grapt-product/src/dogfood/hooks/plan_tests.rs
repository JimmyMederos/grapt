//! Real configured argv regressions for lifecycle planning, without provider I/O.
use crate::dogfood::catalog_config::CatalogDocument;
use crate::dogfood::hooks::config::HookSettings;
use crate::dogfood::hooks::{plan::LifecyclePlan, Event, HookRuntime};
use crate::dogfood::shell_environment::Environment;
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
        let value = grapt_config::decode(&bytes, crate::dogfood::catalog_config::bounds()?)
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
    crate::dogfood::test_gateway::TestGateway,
    grapt_types::SessionId,
);

/// A runtime over the user config `value` that records its notices durably
/// in a fresh Session.
fn warning_runtime(fixture: &Fixture, value: &serde_json::Value) -> Result<Warned, String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    let value = grapt_config::decode(&bytes, crate::dogfood::catalog_config::bounds()?)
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
    let inbox = crate::dogfood::test_gateway::TestGateway::start(store)?;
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
        notices: Some(crate::dogfood::hooks::NoticeContext {
            gateway: inbox.gateway(),
            ids,
            clock,
            scope: grapt_session::notice::LifecycleHookScope::Session,
        }),
        process_owner: None,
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
