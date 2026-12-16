use super::*;
use crate::application::test_gateway::TestGateway;
use crate::commit_fault;
use grapt_store::event::session_terminal::TerminalFact;
use grapt_store::event::session_terminal::TerminalState;
use grapt_types::DeterministicAuthorities;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const TEST: &str = "tools::terminal::tests::observed::completion_survives_eviction_and_owner_loss_without_replaying_commands";
const CRASH_PATH: &str = "GRAPT_TERMINAL_OWNER_LOSS_DATABASE";
const CRASH_SESSION: &str = "GRAPT_TERMINAL_OWNER_LOSS_SESSION";

fn crash_after_admission() -> TestResult {
    let Some(path) = std::env::var_os(CRASH_PATH) else {
        return Ok(());
    };
    let owner = session(&std::env::var(CRASH_SESSION)?)?;
    let mut store = grapt_store::EventStore::open(Path::new(&path), "terminal-owner-loss")?;
    let ids = OsRandomIds::seed()?;
    let clock = SystemClock;
    let fact = grapt_store::event::session_terminal::TerminalFact::new(
        owner,
        operation("op_retained_owner_loss")?,
        TerminalState::Starting,
        None,
    )?;
    grapt_session::terminal::record(
        &mut store,
        &DeterministicAuthorities::new(&clock, &ids),
        &fact,
    )?;
    // Leave without running store, registry or runtime destructors. No command
    // may be recreated from this durable admission after its owner disappears.
    std::process::exit(86);
}

/// The latest durable terminal fact, read on the gateway's writer.
async fn latest(
    gateway: &InboxGateway,
    session: &SessionId,
    operation: &OperationId,
) -> Result<Option<TerminalFact>, Box<dyn std::error::Error>> {
    let (session, operation) = (session.clone(), operation.clone());
    Ok(gateway
        .exclusive(move |inbox| {
            grapt_session::terminal::latest(inbox.store(), &session, &operation)
        })
        .await??)
}

async fn settled(entry: &Entry) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !entry.evictable() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "terminal owner did not settle".into())
}

#[tokio::test]
async fn cancelled_exec_waiting_for_settlement_leaves_no_starting_fact() -> TestResult {
    use std::future::Future as _;
    use std::task::Poll;

    let scratch = super::super::super::tests::Scratch::new()?;
    let ids = Arc::new(OsRandomIds::seed()?);
    let clock = Arc::new(SystemClock);
    let mut store = grapt_store::EventStore::open_in_memory()?;
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_terminal_wait").ok_or("project")?,
        scratch.0.to_string_lossy(),
        "terminal cancellation",
    )?;
    let session = grapt_session::create_session(
        &mut store,
        &DeterministicAuthorities::new(&*clock, &*ids),
        &seed,
        &mut [],
    )?
    .session;
    let fixture = TestGateway::start(store)?;
    let registry = TerminalRegistry::with_history(fixture.gateway(), ids, clock);
    let earlier = registry.reserve(
        session.clone(),
        operation("op_settling")?,
        spec(&scratch.0, "exit 0", false)?,
    )?;
    let _settling = earlier.ending.try_acquire()?;

    let operation = operation("op_cancelled_while_waiting")?;
    let mut waiting = Box::pin(registry.exec(
        &session,
        operation.clone(),
        spec(&scratch.0, "exit 0", false)?,
    ));
    std::future::poll_fn(|cx| {
        assert!(waiting.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(waiting);

    assert!(!registry.contains(&session, &operation));
    assert!(latest(&fixture.gateway(), &session, &operation)
        .await?
        .is_none());
    Ok(())
}

/// Create the Session that owns this test's terminals.
async fn create_owner(
    inbox: &InboxGateway,
    clock: &Arc<SystemClock>,
    ids: &Arc<OsRandomIds>,
    root: &Path,
) -> Result<SessionId, Box<dyn std::error::Error>> {
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_terminal_retention").ok_or("project")?,
        root.to_string_lossy(),
        "terminal retention",
    )?;
    let (seed_clock, seed_ids) = (Arc::clone(clock), Arc::clone(ids));
    Ok(inbox
        .exclusive(move |inbox| {
            let authorities = DeterministicAuthorities::new(&*seed_clock, &*seed_ids);
            grapt_session::create_session(inbox.store_mut(), &authorities, &seed, &mut [])
                .map(|created| created.session)
        })
        .await??)
}

/// Run `spec` as `id` and acknowledge its first output page.
async fn exec_captured(
    registry: &TerminalRegistry,
    owner: &SessionId,
    id: OperationId,
    spec: ExecSpec,
) -> TestResult {
    let (bytes, delivery) = registry.exec(owner, id, spec).await.map_err(|e| e.detail)?;
    delivery.captured();
    drop(bytes);
    Ok(())
}

/// Poll `id` with empty input and acknowledge the page.
async fn poll_captured(
    registry: &TerminalRegistry,
    owner: &SessionId,
    id: &OperationId,
) -> TestResult {
    let (bytes, delivery) = registry
        .stdin(
            owner,
            &StdinSpec {
                operation: id.clone(),
                chars: String::new(),
                wait_ms: 5_000,
                page_bytes: 40_000,
                cursor: None,
                line: None,
                shell_containment: grapt_permission::preset::ShellContainment::Uncontained,
            },
        )
        .await
        .map_err(|error| error.detail)?;
    delivery.captured();
    drop(bytes);
    Ok(())
}

/// Make every event insert after the first `allowed` fail until dropped.
fn fail_after(
    inbox: &InboxGateway,
    allowed: usize,
) -> Result<commit_fault::CommitFault, Box<dyn std::error::Error>> {
    Ok(crate::application::read_projection::blocking(|| {
        inbox.exclusive_blocking(move |inbox| {
            commit_fault::CommitFault::install(
                inbox.store_mut(),
                rusqlite::hooks::Action::SQLITE_INSERT,
                "event",
                allowed,
            )
        })
    })??)
}

/// While admission cannot be saved, the command is refused before it runs.
async fn assert_unsaved_admission_refused(
    registry: &TerminalRegistry,
    owner: &SessionId,
    root: &Path,
    command: &str,
) -> TestResult {
    let refused = registry
        .exec(
            owner,
            operation("op_admission_refused")?,
            spec(root, command, false)?,
        )
        .await;
    assert!(
        !root.join("marker").exists(),
        "a command ran before its admission was saved"
    );
    assert!(refused.is_err(), "failed admission was accepted");
    drop(refused);
    Ok(())
}

/// A start that never ran and whose end could not be saved says both in its
/// receipt and its detail, and names its operation for recovery.
async fn assert_unsaved_no_start(
    registry: &TerminalRegistry,
    owner: &SessionId,
    no_start: &OperationId,
    root: &Path,
    command: &str,
) -> TestResult {
    let mut denied = spec(root, command, false)?;
    denied.program = root.to_owned();
    let error = registry
        .exec(owner, no_start.clone(), denied)
        .await
        .err()
        .ok_or("directory was accepted as a program")?;
    let detail = &error.detail;
    let receipt = sandbox::receipt(detail)
        .ok_or("terminal persistence failure corrupted the execution receipt")?;
    assert_eq!(receipt["ran"], false, "{detail}");
    let cause = receipt["error"].as_str().ok_or("failure receipt cause")?;
    assert!(cause.contains("terminal end could not be saved"), "{cause}");
    assert!(cause.contains(no_start.as_str()), "{cause}");
    assert!(
        detail.contains("terminal end could not be saved"),
        "{detail}"
    );
    assert!(detail.contains(no_start.as_str()), "{detail}");
    Ok(())
}

/// Run `first` while its end cannot be saved: the process ends, but its
/// handle stays retained and history still shows the admission.
async fn retain_unsaved_end(
    registry: &TerminalRegistry,
    inbox: &InboxGateway,
    owner: &SessionId,
    first: &OperationId,
    spec: ExecSpec,
) -> Result<Arc<Entry>, Box<dyn std::error::Error>> {
    exec_captured(registry, owner, first.clone(), spec).await?;
    let entry = registry.lookup(owner, first).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while lock(&entry.observation).persistence_error.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(
        !entry.evictable(),
        "an unsaved process end released its handle"
    );
    assert_eq!(
        latest(inbox, owner, first)
            .await?
            .ok_or("admission")?
            .state(),
        &TerminalState::Starting
    );
    Ok(entry)
}

/// Run and settle a full Session's worth of terminals, so older settled
/// handles are evicted.
async fn fill_session_resources(
    registry: &TerminalRegistry,
    owner: &SessionId,
    root: &Path,
) -> TestResult {
    for index in 0..SESSION_RESOURCES {
        let id = operation(&format!("op_retained_successor_{index}"))?;
        exec_captured(registry, owner, id.clone(), spec(root, "exit 0", false)?).await?;
        let entry = registry.lookup(owner, &id).await?;
        settled(&entry).await?;
    }
    Ok(())
}

/// An evicted terminal is neither restarted nor resurrected, still reports
/// its end to its owner and stays hidden from other Sessions.
async fn assert_evicted(
    registry: &TerminalRegistry,
    owner: &SessionId,
    first: &OperationId,
    root: &Path,
    command: &str,
) -> TestResult {
    assert!(!registry.contains(owner, first));
    let replay = registry
        .exec(owner, first.clone(), spec(root, command, false)?)
        .await;
    assert!(
        replay.is_err(),
        "a completed command was restarted after eviction"
    );
    drop(replay);
    let error = registry
        .lookup(owner, first)
        .await
        .err()
        .ok_or("evicted handle was resurrected")?;
    assert!(
        error.to_string().contains("exited with status 17"),
        "{error}"
    );
    let foreign = session("ses_foreign_retention")?;
    let error = registry
        .lookup(&foreign, first)
        .await
        .err()
        .ok_or("foreign terminal was exposed")?;
    assert!(!error.to_string().contains("status 17"), "{error}");
    Ok(())
}

/// Rerun this test in a child that saves a terminal admission and exits
/// without destructors: an owner lost after durable admission.
async fn lose_owner_after_admission(path: &Path, owner: &SessionId) -> TestResult {
    let status = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST, "--nocapture"])
            .env(CRASH_PATH, path)
            .env(CRASH_SESSION, owner.as_str())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .status(),
    )
    .await??;
    assert_eq!(
        status.code(),
        Some(86),
        "owner did not exit after durable admission"
    );
    Ok(())
}

/// After reopening the store, the completed terminal reports its end and
/// the lost owner's admission is settled as lost; neither is recreated.
async fn assert_reopened_without_replay(
    path: &Path,
    ids: Arc<OsRandomIds>,
    clock: Arc<SystemClock>,
    owner: &SessionId,
    first: &OperationId,
    lost: &OperationId,
) -> TestResult {
    let reopened = TestGateway::start(grapt_store::EventStore::open(path, "terminal-retention")?)?;
    let registry = TerminalRegistry::with_history(reopened.gateway(), ids, clock);
    let error = registry
        .lookup(owner, first)
        .await
        .err()
        .ok_or("reopen recreated an old handle")?;
    assert!(
        error.to_string().contains("exited with status 17"),
        "{error}"
    );
    let error = registry
        .lookup(owner, lost)
        .await
        .err()
        .ok_or("lost owner recreated a command")?;
    assert!(error.to_string().contains("handle was lost"), "{error}");
    assert!(matches!(
        latest(&reopened.gateway(), owner, lost)
            .await?
            .ok_or("lost fact")?
            .state(),
        TerminalState::Lost { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn completion_survives_eviction_and_owner_loss_without_replaying_commands() -> TestResult {
    crash_after_admission()?;
    let scratch = super::super::super::tests::Scratch::new()?;
    let path = scratch.0.join("terminal.sqlite3");
    let ids = Arc::new(OsRandomIds::seed()?);
    let clock = Arc::new(SystemClock);
    // Owned here, not by a fixture, so the store can be closed before the
    // owner-loss child opens it.
    let store_owner = grapt_session::inbox::InboxGatewayOwner::start(
        grapt_store::EventStore::open(&path, "terminal-retention")?,
        grapt_store::gateway::GatewayConfig::default(),
    )?;
    let inbox = store_owner.handle();
    let owner = create_owner(&inbox, &clock, &ids, &scratch.0).await?;
    let registry =
        TerminalRegistry::with_history(inbox.clone(), Arc::clone(&ids), Arc::clone(&clock));
    let first = operation("op_retained_exit")?;
    let command = if cfg!(windows) {
        "echo ran>>marker&exit /b 17"
    } else {
        "printf 'ran\n' >> marker; exit 17"
    };
    let mut fault = fail_after(&inbox, 0)?;
    assert_unsaved_admission_refused(&registry, &owner, &scratch.0, command).await?;
    drop(fault);
    fault = fail_after(&inbox, 1)?;
    let no_start = operation("op_no_start_end_failed")?;
    assert_unsaved_no_start(&registry, &owner, &no_start, &scratch.0, command).await?;
    drop(fault);
    // Allow the earlier refusal and the new admission, then fail the end.
    fault = fail_after(&inbox, 2)?;
    let first_spec = spec(&scratch.0, command, false)?;
    let entry = retain_unsaved_end(&registry, &inbox, &owner, &first, first_spec).await?;
    drop(fault);
    poll_captured(&registry, &owner, &first).await?;
    settled(&entry).await?;
    assert!(entry.evictable());
    let fact = latest(&inbox, &owner, &first)
        .await?
        .ok_or("completion was not saved by polling after storage recovered")?;
    assert_eq!(fact.state(), &TerminalState::Exited { code: 17 });
    drop(entry);
    fill_session_resources(&registry, &owner, &scratch.0).await?;
    assert!(
        matches!(
            latest(&inbox, &owner, &no_start)
                .await?
                .ok_or("failed start admission")?
                .state(),
            TerminalState::NotStarted { .. }
        ),
        "no-start outcome was not saved after storage recovered"
    );
    assert_evicted(&registry, &owner, &first, &scratch.0, command).await?;
    let lost = operation("op_retained_owner_loss")?;
    drop(registry);
    drop(inbox);
    drop(tokio::time::timeout(Duration::from_secs(5), store_owner.close()).await??);
    lose_owner_after_admission(&path, &owner).await?;
    assert_reopened_without_replay(&path, ids, clock, &owner, &first, &lost).await?;
    assert_eq!(
        std::fs::read_to_string(scratch.0.join("marker"))?
            .lines()
            .collect::<Vec<_>>(),
        ["ran"]
    );
    Ok(())
}
