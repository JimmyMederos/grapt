use super::*;

fn git(root: &std::path::Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let output = std::process::Command::new("git")
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .current_dir(root)
        .args([
            "-c",
            if cfg!(windows) {
                "core.hooksPath=NUL"
            } else {
                "core.hooksPath=/dev/null"
            },
        ])
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "fixture Git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

pub(super) fn commit_source(root: &std::path::Path) -> TestResult {
    std::fs::create_dir(root.join("nested"))?;
    std::fs::write(root.join("nested/file.txt"), "committed")?;
    git(root, &["add", "nested/file.txt"])?;
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "initial",
        ],
    )?;
    Ok(())
}

#[tokio::test]
async fn prepared_worktrees_preserve_parent_edits_nested_cwd_and_child_lineage() -> TestResult {
    let root = Root::new()?;
    commit_source(&root.0)?;
    std::fs::write(root.0.join("nested/file.txt"), "parent edit")?;
    let (app, _driver) = crate::dogfood::test_provider::open(
        &root.0,
        grapt_store::EventStore::open_in_memory()?,
        &target()?,
        crate::dogfood::event_hub()?,
        crate::dogfood::plugins::PluginRuntime::empty(),
    )?;
    let source = root.0.join("nested");
    let parent = a_parent(&app, source.to_str().ok_or("fixture path encoding")?)?;
    let agent = AgentId::new("agt_live_headless1").ok_or("agent")?;
    let mut directories = Vec::new();
    for _ in 0..2 {
        let options = ChildOptions::new(SubagentMode::Background)
            .with_worktree(&app, &parent)
            .await?;
        let child = admit_with_options(&app, &parent, &agent, "isolated task", None, &options)?;
        let record = app.get_record(&child.session)?;
        let directory = std::path::Path::new(record.placement.directory());
        assert_eq!(record.parent.as_ref(), Some(&parent));
        assert_eq!(record.preset.as_deref(), Some("author"));
        assert!(directory.ends_with("nested"));
        assert_eq!(
            std::fs::read_to_string(directory.join("file.txt"))?,
            "committed"
        );
        assert!(directory
            .parent()
            .ok_or("checkout root")?
            .join(".git")
            .is_file());
        assert!(directory.starts_with(std::fs::canonicalize(root.0.join("worktrees"))?));
        directories.push(directory.to_owned());
    }
    assert_ne!(directories[0], directories[1]);
    assert_eq!(
        std::fs::read_to_string(source.join("file.txt"))?,
        "parent edit"
    );
    Ok(())
}

#[tokio::test]
async fn a_prepared_checkout_cannot_be_admitted_for_another_parent() -> TestResult {
    let root = Root::new()?;
    commit_source(&root.0)?;
    let (app, _driver) = crate::dogfood::test_provider::open(
        &root.0,
        grapt_store::EventStore::open_in_memory()?,
        &target()?,
        crate::dogfood::event_hub()?,
        crate::dogfood::plugins::PluginRuntime::empty(),
    )?;
    let directory = root.0.to_str().ok_or("fixture path encoding")?;
    let parent = a_parent(&app, directory)?;
    let other = a_parent(&app, directory)?;
    let agent = AgentId::new("agt_live_headless1").ok_or("agent")?;
    let options = ChildOptions::new(SubagentMode::Background)
        .with_worktree(&app, &parent)
        .await?;
    let count = || -> Result<i64, Box<dyn std::error::Error>> {
        on_writer(&app, |held| {
            Ok(held
                .store()
                .connection()
                .query_row("SELECT COUNT(*) FROM event", [], |row| row.get(0))?)
        })
    };
    let before = count()?;
    assert!(admit_with_options(&app, &other, &agent, "wrong parent", None, &options).is_err());
    assert_eq!(
        count()?,
        before,
        "refused placement created durable child state"
    );
    assert!(root.0.join("worktrees").is_dir());
    Ok(())
}

#[tokio::test]
async fn unborn_repository_and_blocked_destination_refuse_without_admission() -> TestResult {
    let root = Root::new()?;
    let (app, _driver) = crate::dogfood::test_provider::open(
        &root.0,
        grapt_store::EventStore::open_in_memory()?,
        &target()?,
        crate::dogfood::event_hub()?,
        crate::dogfood::plugins::PluginRuntime::empty(),
    )?;
    let parent = a_parent(&app, root.0.to_str().ok_or("fixture path encoding")?)?;
    let count = || -> Result<i64, Box<dyn std::error::Error>> {
        on_writer(&app, |held| {
            Ok(held
                .store()
                .connection()
                .query_row("SELECT COUNT(*) FROM event", [], |row| row.get(0))?)
        })
    };
    let before = count()?;
    assert!(ChildOptions::new(SubagentMode::Background)
        .with_worktree(&app, &parent)
        .await
        .is_err());
    assert_eq!(count()?, before);
    std::fs::remove_dir(root.0.join("worktrees"))?;
    std::fs::write(root.0.join("worktrees"), "keep this file")?;
    let error = ChildOptions::new(SubagentMode::Background)
        .with_worktree(&app, &parent)
        .await
        .err()
        .ok_or("a file was accepted as the worktree container")?;
    assert!(error.to_string().contains("real directory"), "{error}");
    assert_eq!(count()?, before);
    assert_eq!(
        std::fs::read_to_string(root.0.join("worktrees"))?,
        "keep this file"
    );
    Ok(())
}

/// A child spawned into a fresh checkout under custody, then dropped (after
/// the driver's claim when `claimed`): its status, checkout, active children.
async fn dropped_spawn(
    claimed: bool,
) -> Result<(grapt_session::subagent::OperationStatus, bool, i64), Box<dyn std::error::Error>> {
    let root = Root::new()?;
    commit_source(&root.0)?;
    let (app, mut driver) = crate::dogfood::test_provider::open(
        &root.0,
        grapt_store::EventStore::open_in_memory()?,
        &target()?,
        crate::dogfood::event_hub()?,
        crate::dogfood::plugins::PluginRuntime::empty(),
    )?;
    let parent = a_parent(&app, root.0.to_str().ok_or("fixture path encoding")?)?;
    let agent = AgentId::new("agt_live_headless1").ok_or("agent")?;
    let (mut custody, options) = crate::dogfood::subagent::SettleOnDrop::begin(
        app.clone(),
        parent.clone(),
        ChildOptions::new(SubagentMode::Background),
        true,
    )
    .await?;
    let child = admit_with_options(&app, &parent, &agent, "spawn", None, &options)?;
    custody.admitted(child.operation.clone());
    let checkout = std::path::PathBuf::from(app.get_record(&child.session)?.placement.directory());
    if claimed {
        crate::dogfood::subagent::claim_single_prompt(&app, &child.session)?;
    }
    drop(custody);
    driver.run_until(std::future::ready(())).await?;
    let (session, parent) = (child.session.clone(), parent.clone());
    let (status, active) = on_writer(&app, move |held| {
        let status = grapt_session::subagent::service::child_operation_on(held.store(), &session)?
            .ok_or("child operation")?
            .1;
        let active: i64 = held.store().connection().query_row(
            "SELECT COUNT(*) FROM subagent_operation
             WHERE parent_session_id = ?1 AND status IN ('admitted', 'running', 'ambiguous')",
            [parent.as_str()],
            |row| row.get(0),
        )?;
        Ok((status, active))
    })?;
    Ok((status, checkout.exists(), active))
}

/// A spawn dropped after admission but before the prompt driver claimed the
/// child (the tool was cancelled) settles the child and removes its checkout,
/// so the parent has no active child left to wait on.
#[tokio::test]
async fn a_spawn_dropped_before_its_claim_settles_the_child_and_removes_its_checkout() -> TestResult
{
    let (status, exists, active) = dropped_spawn(false).await?;
    assert_eq!(
        status,
        grapt_session::subagent::OperationStatus::Terminal(
            grapt_session::subagent::SubagentTerminal::Cancelled(
                grapt_session::subagent::SubagentCancelReason::Interrupted
            )
        )
    );
    assert!(!exists, "the unused child checkout was left on disk");
    assert_eq!(
        active, 0,
        "the parent still waits on a child that never ran"
    );
    Ok(())
}

/// Once the prompt driver claimed the child, dropping the spawn leaves the
/// child running in its checkout: that owner settles it.
#[tokio::test]
async fn a_spawn_dropped_after_its_claim_leaves_the_child_to_its_owner() -> TestResult {
    let (status, exists, active) = dropped_spawn(true).await?;
    assert!(matches!(
        status,
        grapt_session::subagent::OperationStatus::Running(_)
    ));
    assert!(exists, "a claimed child's checkout was removed");
    assert_eq!(active, 1);
    Ok(())
}

#[tokio::test]
async fn cancelling_spawn_during_real_git_creation_removes_the_registration_at_shutdown(
) -> TestResult {
    let root = Root::new()?;
    commit_source(&root.0)?;
    let (app, mut driver) = crate::dogfood::test_provider::open(
        &root.0,
        grapt_store::EventStore::open_in_memory()?,
        &target()?,
        crate::dogfood::event_hub()?,
        crate::dogfood::plugins::PluginRuntime::empty(),
    )?;
    let parent = a_parent(&app, root.0.to_str().ok_or("fixture path encoding")?)?;
    let registered = async {
        let registrations = root.0.join(".git/worktrees");
        loop {
            match std::fs::read_dir(&registrations) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = entry?;
                        if entry.path().join("gitdir").is_file() {
                            let file = root
                                .0
                                .join("worktrees")
                                .join(entry.file_name())
                                .join("nested/file.txt");
                            assert!(
                                !file.exists(),
                                "Git populated the checkout before cancellation"
                            );
                            return Ok::<_, std::io::Error>(());
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            };
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            biased;
            witness = registered => Ok::<_, Box<dyn std::error::Error>>(witness?),
            _ = crate::dogfood::subagent::SettleOnDrop::begin(
                app.clone(), parent, ChildOptions::new(SubagentMode::Background), true,
            ) => Err("Git creation returned before the cancellation point".into()),
        }
    })
    .await??;
    let count = || {
        git(&root.0, &["worktree", "list", "--porcelain"]).map(|output| {
            output
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count()
        })
    };
    assert_eq!(
        count()?,
        2,
        "the test must cancel after Git registers the child"
    );
    driver.run_until(std::future::ready(())).await?;
    assert_eq!(count()?, 1);
    assert_eq!(std::fs::read_dir(root.0.join("worktrees"))?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn sqlite_refusal_preserves_spawn_custody_until_atomic_settlement() -> TestResult {
    use grapt_session::subagent::{service as subagent_service, OperationStatus, SubagentTerminal};

    let root = Root::new()?;
    let (app, mut driver) = crate::dogfood::test_provider::open(
        &root.0,
        grapt_store::EventStore::open_in_memory()?,
        &target()?,
        crate::dogfood::event_hub()?,
        crate::dogfood::plugins::PluginRuntime::empty(),
    )?;
    let parent = a_parent(&app, root.0.to_str().ok_or("fixture path encoding")?)?;
    let agent = AgentId::new("agt_live_headless1").ok_or("agent")?;
    let (mut custody, options) = crate::dogfood::subagent::SettleOnDrop::begin(
        app.clone(),
        parent.clone(),
        ChildOptions::new(SubagentMode::Background),
        false,
    )
    .await?;
    let child = admit_with_options(&app, &parent, &agent, "spawn", None, &options)?;
    custody.admitted(child.operation);
    on_writer(&app, |inbox| {
        let transaction = inbox.store_mut().governed_transaction()?;
        transaction.execute(
            "CREATE TEMP TRIGGER refuse_child_terminal BEFORE UPDATE OF status ON subagent_operation
             WHEN NEW.status = 'failed'
             BEGIN SELECT RAISE(ABORT, 'fixture write refusal'); END;",
            [],
        )?;
        transaction.commit()?.discard();
        Ok(())
    })?;
    let terminal = SubagentTerminal::Failed {
        error: "failed to submit the child".into(),
    };
    let refusal = custody
        .fail(terminal.clone())
        .await
        .err()
        .ok_or("expected injected write error")?;
    assert!(refusal.to_string().contains("fixture write refusal"));
    let mut causes = std::iter::successors(Some(&refusal as &dyn std::error::Error), |cause| {
        cause.source()
    });
    assert!(causes
        .into_iter()
        .any(|cause| cause.is::<rusqlite::Error>()));
    let status = || {
        let session = child.session.clone();
        on_writer(&app, move |inbox| {
            Ok(
                subagent_service::child_operation_on(inbox.store(), &session)?
                    .ok_or("child operation")?
                    .1,
            )
        })
    };
    assert_eq!(status()?, OperationStatus::Admitted);
    on_writer(&app, |inbox| {
        let transaction = inbox.store_mut().governed_transaction()?;
        transaction.execute("DROP TRIGGER refuse_child_terminal", [])?;
        transaction.commit()?.discard();
        Ok(())
    })?;
    driver.run_until(std::future::ready(())).await?;
    assert_eq!(status()?, OperationStatus::Terminal(terminal));
    let active: i64 = on_writer(&app, move |inbox| {
        Ok(inbox.store().connection().query_row(
            "SELECT COUNT(*) FROM subagent_operation
             WHERE parent_session_id = ?1 AND status IN ('admitted', 'running', 'ambiguous')",
            [parent.as_str()],
            |row| row.get(0),
        )?)
    })?;
    assert_eq!(active, 0);
    Ok(())
}
