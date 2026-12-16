//! Public cleanup argv/run regression, using only a freshly created synthetic
//! service and owner APIs. No daily-driver database or provider is involved.
use super::tests::{initialize, seed, Clock, ConservativePermissions, Ids};
use super::*;
use crate::inbox::{AdmitRequest, Inbox, PromoteScope};
use crate::{execution, SessionHistoryStore};
use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, ReadBudget, Sensitivity,
};
use grapt_store::event::{
    session_message::{AssistantMessageOpenedFact, ContentAppendedFact},
    session_step_ended::StepEndedFact,
    session_tool_identity,
    session_tool_terminal::ToolTerminalFact,
};
use grapt_types::{
    ContentKind, ContentOrdinal, DeliveryMode, EventId, EventVersion, ExecutionId, MessageId,
    NormalizedContentItem, PhysicalAttemptId, ProviderCompletionDisposition, StepNumber,
    ToolCallId, ToolDefinitionId, ToolExecution, ToolTerminalOutcome,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

fn run_offline(
    command: &CleanupCommand,
    engine_version: &str,
    clock: &dyn ClockAuthority,
    ids: &dyn IdAuthority,
) -> std::result::Result<CleanupReport, CleanupError> {
    command.run_with_lock::<ConservativePermissions, _, _>(engine_version, clock, ids, |_| Ok(()))
}

#[test]
fn public_cleanup_tombstones_completed_work_without_discarding_history_or_pending_work() -> Result {
    let directory = std::env::temp_dir().join(format!(
        "grapt-session-cleanup-worked-{}",
        std::process::id()
    ));
    // Refuse a collision; never clear a directory this fixture did not create.
    std::fs::create_dir(&directory)?;
    let fixture = Fixture(directory);
    let database = fixture.0.join("database.sqlite3");
    let ids = Ids::default();
    let WorkedCleanup {
        sessions,
        artifacts,
        captured,
        before,
    } = prepare_worked_cleanup(&fixture.0, &database, &ids)?;
    let WorkedSessions {
        current,
        recent,
        active,
        pending,
        parent,
        child,
        done,
        effect,
    } = sessions;
    let parse = |apply| cleanup_args(&fixture, &current, apply);
    let dry = run_offline(&parse(false)?, "cleanup-regression", &Clock(200), &ids)?;
    assert!(!dry.applied);
    assert!(dry
        .sessions
        .iter()
        .any(|row| row.session == done && row.disposition == CleanupDisposition::Eligible));
    assert!(dry
        .sessions
        .iter()
        .filter(|row| row.session != done)
        .all(|row| matches!(row.disposition, CleanupDisposition::Retained(_))));
    let log = EventLog::open_read_only(&database)?;
    assert_eq!(
        log.with_read_snapshot(|snapshot| snapshot
            .prepare("SELECT count(*) FROM event")
            .map_err(|error| error.to_string())?
            .query_row([], |row| row.get::<_, i64>(0))
            .map_err(|error| error.to_string()))?,
        before
    );
    drop(log);
    let applied = run_offline(&parse(true)?, "cleanup-regression", &Clock(200), &ids)?;
    assert!(applied.applied);
    assert!(applied
        .sessions
        .iter()
        .any(|row| row.session == done && row.disposition == CleanupDisposition::Tombstoned));
    for session in [
        &current, &recent, &active, &pending, &parent, &child, &effect,
    ] {
        assert!(applied.sessions.iter().any(|row| &row.session == session
            && matches!(row.disposition, CleanupDisposition::Retained(_))));
    }
    assert_work_preserved(&database, before, &done, &artifacts, captured.reference())?;
    assert!(
        run_offline(&parse(false)?, "cleanup-regression", &Clock(200), &ids)?
            .sessions
            .iter()
            .any(|row| row.session == done
                && matches!(row.disposition, CleanupDisposition::Retained(_)))
    );
    // Simulate a later owner with unresolved session work: schema discovery
    // must refuse it, not infer that every unknown table is historical.
    let future = rusqlite::Connection::open(&database)?;
    future.execute_batch("CREATE TABLE future_pending_effect (session_id TEXT NOT NULL)")?;
    future.execute(
        "INSERT INTO future_pending_effect(session_id) VALUES (?1)",
        [pending.as_str()],
    )?;
    assert!(matches!(
        run_offline(&parse(true)?, "cleanup-regression", &Clock(200), &ids),
        Err(CleanupError::Evidence(_))
    ));
    Ok(())
}

struct WorkedCleanup {
    sessions: WorkedSessions,
    artifacts: FilesystemArtifactStore,
    captured: grapt_store::artifact::CapturedArtifact,
    before: i64,
}

struct WorkedSessions {
    current: SessionId,
    recent: SessionId,
    active: SessionId,
    pending: SessionId,
    parent: SessionId,
    child: SessionId,
    done: SessionId,
    effect: SessionId,
}

fn seed_sessions(store: &mut EventStore, ids: &Ids) -> Result<WorkedSessions> {
    let current = seed(store, ids, "ses_current", None, 10)?;
    let recent = seed(store, ids, "ses_recent", None, 100)?;
    let active = seed(store, ids, "ses_active", None, 10)?;
    let pending = seed(store, ids, "ses_pending", None, 10)?;
    let parent = seed(store, ids, "ses_parent", None, 10)?;
    let child = seed(store, ids, "ses_child", Some(&parent), 10)?;
    let done = seed(store, ids, "ses_worked", None, 10)?;
    let effect = seed(store, ids, "ses_pending_effect", None, 10)?;
    Ok(WorkedSessions {
        current,
        recent,
        active,
        pending,
        parent,
        child,
        done,
        effect,
    })
}

fn prepare_worked_cleanup(
    root: &std::path::Path,
    database: &std::path::Path,
    ids: &Ids,
) -> Result<WorkedCleanup> {
    let mut owned = EventStore::open_owned_with_authorities(
        database,
        "cleanup-regression",
        OwnedOpenAuthority::Initialize,
        &Clock(1),
        ids,
    )?;
    initialize(owned.store_mut())?;
    let mut inbox = Inbox::new(owned.into_store())?;
    let sessions = seed_sessions(inbox.store_mut(), ids)?;
    let WorkedSessions {
        active,
        pending,
        done,
        effect,
        ..
    } = &sessions;
    let auth = DeterministicAuthorities::new(&Clock(20), ids);
    execution::begin(
        inbox.store_mut(),
        &auth,
        active,
        &ExecutionId::new("active").ok_or("execution")?,
    )?;
    let input: MessageId = "msg_worked_input".parse()?;
    inbox.admit(AdmitRequest {
        event_id: &"evt_worked_input".parse()?,
        session: done,
        input: &input,
        text: "inspect the repository",
        delivery: DeliveryMode::Queue,
        resume: false,
        created_ms: 20,
    })?;
    let promoted: EventId = "evt_worked_promoted".parse()?;
    inbox
        .promote_next(
            done,
            PromoteScope::InputAtIdle,
            &mut || promoted.clone(),
            20,
        )?
        .ok_or("input was not promoted")?;
    inbox.admit(AdmitRequest {
        event_id: &"evt_keep_input".parse()?,
        session: pending,
        input: &"msg_keep_input".parse()?,
        text: "still queued",
        delivery: DeliveryMode::Queue,
        resume: false,
        created_ms: 20,
    })?;
    let artifacts = FilesystemArtifactStore::open(
        root.join("artifacts"),
        b"fixture-only".to_vec(),
        Box::new(Clock(20)),
    )?;
    let captured = artifacts.capture(
        "repository inspected".as_bytes(),
        CaptureBound::new(1024, 64).ok_or("bound")?,
        ArtifactKind::CapturedOutput,
        Sensitivity::Ordinary,
    )?;
    let tool_input = artifacts.capture(
        br#"{"path":"README.md"}"#.as_slice(),
        CaptureBound::new(1024, 64).ok_or("bound")?,
        ArtifactKind::CapturedOutput,
        Sensitivity::Ordinary,
    )?;
    for (session, label, pending_tool) in [(done, "done", false), (effect, "effect", true)] {
        record_work(
            &mut inbox,
            &auth,
            ids,
            session,
            label,
            pending_tool,
            (&captured, &tool_input),
        )?;
    }
    let before: i64 =
        inbox
            .store()
            .connection()
            .query_row("SELECT count(*) FROM event", [], |row| row.get(0))?;
    drop(inbox);
    Ok(WorkedCleanup {
        sessions,
        artifacts,
        captured,
        before,
    })
}

fn record_work(
    inbox: &mut Inbox,
    auth: &DeterministicAuthorities<'_>,
    ids: &Ids,
    session: &SessionId,
    label: &str,
    pending_tool: bool,
    (captured, tool_input): (
        &grapt_store::artifact::CapturedArtifact,
        &grapt_store::artifact::CapturedArtifact,
    ),
) -> Result {
    let execution = ExecutionId::new(label).ok_or("execution")?;
    execution::begin(inbox.store_mut(), auth, session, &execution)?;
    let attempt = PhysicalAttemptId::new(label).ok_or("attempt")?;
    let message: MessageId = format!("msg_{label}").parse()?;
    let call = ToolCallId::new(label).ok_or("call")?;
    let step = StepNumber::new(1).ok_or("step")?;
    let writer = inbox
        .store()
        .fencing_token(&grapt_store::AggregateId::Session(session.clone()))?;
    let tx = inbox.store_mut().governed_transaction()?;
    let mint = || -> Result<EventId> { Ok(format!("evt_{}", ids.mint().as_str()).parse()?) };
    grapt_store::session_message::record_opened(
        &tx,
        session,
        &mint()?,
        writer,
        20,
        &AssistantMessageOpenedFact::new(attempt.clone(), step, message.clone()),
        &mut [],
    )?;
    grapt_store::session_message::record_appended(
        &tx,
        session,
        &mint()?,
        writer,
        20,
        &ContentAppendedFact::new(
            message.clone(),
            NormalizedContentItem::new(
                ContentOrdinal::FIRST,
                ContentKind::Text,
                captured.reference().clone(),
            ),
            captured.disposition(),
        )?,
        &mut [],
    )?;
    record_tool_input(&tx, session, &mint, writer, (message, &call), tool_input)?;
    if !pending_tool {
        grapt_store::tool_terminal::record(
            &tx,
            session,
            &mint()?,
            writer,
            20,
            &ToolTerminalFact::new(
                attempt,
                call,
                ToolTerminalOutcome::Completed { output: None },
            ),
            &mut [],
        )?;
    }
    grapt_store::step_ended::record(
        &tx,
        session,
        &mint()?,
        writer,
        20,
        &StepEndedFact::new(step, ProviderCompletionDisposition::AssertedComplete),
        &mut [],
    )?;
    tx.commit()?.discard();
    execution::settle(
        inbox.store_mut(),
        auth,
        session,
        &execution,
        execution::Outcome::Succeeded,
    )?;
    Ok(())
}

fn record_tool_input(
    tx: &grapt_store::GovernedTransaction<'_>,
    session: &SessionId,
    mint: &impl Fn() -> Result<EventId>,
    writer: grapt_store::FencedWriter,
    (message, call): (MessageId, &ToolCallId),
    tool_input: &grapt_store::artifact::CapturedArtifact,
) -> Result {
    let identity = session_tool_identity::ToolInputIdentity {
        session: session.clone(),
        message: message.clone(),
        call: call.clone(),
        tool: ToolDefinitionId::new("read").ok_or("tool")?,
        execution: ToolExecution::Local,
    };
    EventStore::append_within(
        tx,
        grapt_store::AppendInput {
            id: &mint()?,
            aggregate: grapt_store::AggregateId::Session(session.clone()),
            writer,
            kind_name: "session.tool.input.started",
            version: EventVersion::new(2).ok_or("version")?,
            created_ms: 20,
            data: &session_tool_identity::encode(&identity),
        },
        &mut [],
    )?;
    grapt_store::session_message::record_appended(
        tx,
        session,
        &mint()?,
        writer,
        20,
        &ContentAppendedFact::new(
            message,
            NormalizedContentItem::new(
                ContentOrdinal::new(1),
                ContentKind::Tool { call: call.clone() },
                tool_input.reference().clone(),
            ),
            tool_input.disposition(),
        )?,
        &mut [],
    )?;
    Ok(())
}

fn cleanup_args(fixture: &Fixture, current: &SessionId, apply: bool) -> Result<CleanupCommand> {
    let mut argv = vec![
        "--service",
        fixture.0.to_str().ok_or("UTF-8 path")?,
        "--cutoff",
        "100",
        "--current-session",
        current.as_str(),
    ];
    if apply {
        argv.push("--apply");
    }
    Ok(CleanupCommand::parse(argv)?)
}

fn assert_work_preserved(
    database: &std::path::Path,
    before: i64,
    done: &SessionId,
    artifacts: &FilesystemArtifactStore,
    captured: &grapt_types::ArtifactRef,
) -> Result {
    let log = EventLog::open_read_only(database)?;
    log.with_read_snapshot(|snapshot| -> std::result::Result<(), String> {
        assert_eq!(snapshot.prepare("SELECT count(*) FROM event WHERE type NOT IN ('session.deleted.1','session.deleted.2')").map_err(|error| error.to_string())?
            .query_row([], |row| row.get::<_, i64>(0)).map_err(|error| error.to_string())?, before);
        Ok(())
    })?;
    drop(log);
    let read = rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let messages = SessionHistoryStore::new(&read).fold(done)?.messages()?;
    assert!(messages
        .iter()
        .any(|message| message.content.is_some() && message.terminal.is_some()));
    assert_eq!(
        artifacts
            .fetch(captured, 0, ReadBudget::new(1024).ok_or("read budget")?)?
            .bytes(),
        b"repository inspected"
    );
    Ok(())
}

#[test]
fn public_cleanup_preserves_current_inbox_audit_and_its_sessions() -> Result {
    let directory = std::env::temp_dir().join(format!(
        "grapt-session-cleanup-audit-{}",
        std::process::id()
    ));
    std::fs::create_dir(&directory)?;
    let fixture = Fixture(directory);
    let database = fixture.0.join("database.sqlite3");
    let ids = Ids::default();
    let mut owned = EventStore::open_owned_with_authorities(
        &database,
        "cleanup-regression",
        OwnedOpenAuthority::Initialize,
        &Clock(1),
        &ids,
    )?;
    initialize(owned.store_mut())?;
    let eligible = seed(owned.store_mut(), &ids, "ses_eligible", None, 10)?;
    let audited = seed(owned.store_mut(), &ids, "ses_audited", None, 10)?;
    let current = seed(owned.store_mut(), &ids, "ses_current", None, 10)?;
    // Model an already-migrated owner row. Its contents are not proof of
    // settled work; cleanup must retain both the bytes and the named session.
    let tx = owned.store_mut().governed_transaction()?;
    tx.execute(
        "INSERT INTO inbox_legacy_synthetic_audit (input_id, session_id, event_data)
         VALUES ('inp_audited', ?1, 'owner audit bytes')",
        [audited.as_str()],
    )?;
    tx.commit()?.discard();
    drop(owned);
    let mut argv = vec![
        "--service",
        fixture.0.to_str().ok_or("UTF-8 path")?,
        "--cutoff",
        "100",
        "--current-session",
        current.as_str(),
    ];
    let dry = run_offline(
        &CleanupCommand::parse(&argv)?,
        "cleanup-regression",
        &Clock(200),
        &ids,
    )?;
    assert!(dry
        .sessions
        .iter()
        .any(|row| row.session == eligible && row.disposition == CleanupDisposition::Eligible));
    argv.push("--apply");
    let applied = run_offline(
        &CleanupCommand::parse(argv)?,
        "cleanup-regression",
        &Clock(200),
        &ids,
    )?;
    assert!(applied
        .sessions
        .iter()
        .any(|row| row.session == eligible && row.disposition == CleanupDisposition::Tombstoned));
    assert!(applied.sessions.iter().any(|row| row.session == audited
        && row.disposition == CleanupDisposition::Retained(RetentionReason::OperationalEvidence)));
    let read = rusqlite::Connection::open_with_flags(
        &database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    assert_eq!(
        read.query_row(
            "SELECT event_data FROM inbox_legacy_synthetic_audit WHERE input_id='inp_audited'",
            [],
            |row| row.get::<_, String>(0),
        )?,
        "owner audit bytes"
    );
    Ok(())
}
