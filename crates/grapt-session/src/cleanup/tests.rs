use super::*;
use crate::inbox::{AdmitRequest, Inbox, InboxProjector};
use crate::service_state;
use crate::{create_session, execution, SessionListProjector, SessionSeed};
use grapt_store::{AggregateId, AppendInput, RemoteMailWakeClaim};
use grapt_types::{DeliveryMode, EventVersion, ExecutionId, IdToken, ProjectId};
use std::cell::Cell;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
pub(super) struct ConservativePermissions {
    saw_permission: bool,
}

impl PermissionEvidence for ConservativePermissions {
    fn observe(
        &mut self,
        _name: &str,
        _version: u32,
        _data: &Value,
    ) -> std::result::Result<(), EvidenceError> {
        self.saw_permission = true;
        Ok(())
    }

    fn unresolved(&self) -> std::result::Result<bool, EvidenceError> {
        Ok(self.saw_permission)
    }
}

#[derive(Debug)]
pub(super) struct Clock(pub(super) i64);
impl ClockAuthority for Clock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.0)
    }
}
#[derive(Debug, Default)]
pub(super) struct Ids(Cell<u32>);
impl IdAuthority for Ids {
    fn mint(&self) -> IdToken {
        self.0.set(self.0.get() + 1);
        match IdToken::new(format!("cleanup_{}", self.0.get())) {
            Some(token) => token,
            None => unreachable!("fixture tokens are nonempty"),
        }
    }
}
fn command(extra: &[&str]) -> Result<CleanupCommand> {
    let root = std::env::current_dir()?;
    let mut argv = vec![
        "--service",
        root.to_str().ok_or("UTF-8 root")?,
        "--cutoff",
        "100",
        "--current-session",
        "ses_current",
    ];
    argv.extend_from_slice(extra);
    Ok(CleanupCommand::parse(argv)?)
}
fn store() -> Result<EventStore> {
    let mut store = EventStore::open_in_memory()?;
    initialize(&mut store)?;
    Ok(store)
}
pub(super) fn initialize(store: &mut EventStore) -> Result {
    let tx = store.governed_transaction()?;
    crate::instruction::InstructionService::ensure_tables_within(&tx)?;
    grapt_store::form::FormService::initialize_within(&tx)?;
    grapt_store::shell_schema::initialize_within(&tx).map_err(|error| error.to_string())?;
    crate::subagent::service::ensure_schema_within(&tx)?;
    tx.commit()?.discard();
    Ok(())
}
pub(super) fn seed(
    store: &mut EventStore,
    ids: &Ids,
    id: &str,
    parent: Option<&SessionId>,
    time: i64,
) -> Result<SessionId> {
    let mut seed = SessionSeed::new(
        ProjectId::new("prj_cleanup").ok_or("project")?,
        "/cleanup-fixture",
        "Cleanup fixture",
    )?
    .with_requested_id(id.parse()?)?;
    if let Some(parent) = parent {
        seed = seed.with_parent(parent.clone());
    }
    Ok(create_session(
        store,
        &DeterministicAuthorities::new(&Clock(time), ids),
        &seed,
        &mut [&mut SessionListProjector],
    )?
    .session)
}

fn record_retired_mail_wake(
    store: &mut EventStore,
    claim: &RemoteMailWakeClaim,
    session: &SessionId,
    text: &str,
    created_ms: i64,
) -> Result {
    let id = "evt_retired_wake".parse()?;
    let aggregate = AggregateId::Session(session.clone());
    let writer = store.fencing_token(&aggregate)?;
    let data = serde_json::json!({
        "sessionID": session.as_str(),
        "inputID": "msg_retired_wake",
        "input": {
            "type": "synthetic",
            "rustAuthorized": true,
            "delivery": "queue",
            "nativeMailWake": true,
            "nativeMailTarget": null,
            "data": {"text": text, "description": "Native inbox wake", "metadata": claim.metadata()}
        }
    });
    let tx = store.governed_transaction()?;
    EventStore::append_within(
        &tx,
        AppendInput {
            id: &id,
            aggregate,
            writer,
            kind_name: "session.input.admitted",
            version: EventVersion::new(1).ok_or("version")?,
            created_ms,
            data: &data,
        },
        &mut [&mut InboxProjector],
    )?;
    claim.consume_within(&tx)?;
    tx.commit()?.discard();
    Ok(())
}

#[test]
fn argv_requires_explicit_scope_and_defaults_to_dry_run() -> Result {
    let dry = command(&[])?;
    assert!(!dry.applies());
    assert_eq!(dry.cutoff().as_millis(), 100);
    assert!(command(&["--apply"])?.applies());
    assert!(CleanupCommand::parse(["--cutoff-ms", "100"]).is_err());
    for extra in [
        ["--cutoff", "101"],
        ["--resume", "ses_other"],
        ["--service", "relative"],
    ] {
        assert!(command(&extra).is_err());
    }
    assert!(command(&["--apply", "--apply"]).is_err());
    Ok(())
}

#[test]
fn public_preview_retains_current_families_work_and_incomplete_executions() -> Result {
    let ids = Ids::default();
    let mut store = store()?;
    let old = seed(&mut store, &ids, "ses_old", None, 10)?;
    let parent = seed(&mut store, &ids, "ses_parent", None, 10)?;
    let child = seed(&mut store, &ids, "ses_child", Some(&parent), 10)?;
    crate::tombstone_session(
        &mut store,
        &DeterministicAuthorities::new(&Clock(20), &ids),
        &child,
    )?;
    // One the user deleted: its history is gone, all but the tombstone.
    let erased = seed(&mut store, &ids, "ses_erased", None, 10)?;
    crate::delete_session(
        &mut store,
        &grapt_store::artifact::FilesystemArtifactStore::in_memory(b"key", Box::new(Clock(20))),
        &DeterministicAuthorities::new(&Clock(20), &ids),
        &erased,
        grapt_store::purge::NamedDigests::new(),
    )?;
    let current = seed(&mut store, &ids, "ses_current", None, 10)?;
    let recent = seed(&mut store, &ids, "ses_recent", None, 100)?;
    let active = seed(&mut store, &ids, "ses_active", None, 10)?;
    let done = seed(&mut store, &ids, "ses_done", None, 10)?;
    let pending = seed(&mut store, &ids, "ses_pending", None, 10)?;
    let auth = DeterministicAuthorities::new(&Clock(20), &ids);
    execution::begin(
        &mut store,
        &auth,
        &active,
        &ExecutionId::new("exe_active").ok_or("execution")?,
    )?;
    let execution = ExecutionId::new("exe_done").ok_or("execution")?;
    execution::begin(&mut store, &auth, &done, &execution)?;
    execution::settle(
        &mut store,
        &auth,
        &done,
        &execution,
        execution::Outcome::Succeeded,
    )?;
    let mut inbox = Inbox::new(store)?;
    inbox.admit(AdmitRequest {
        event_id: &"evt_pending".parse()?,
        session: &pending,
        input: &"msg_pending".parse()?,
        text: "keep this work",
        delivery: DeliveryMode::Queue,
        resume: false,
        created_ms: 20,
    })?;
    let connection = inbox.store().connection();
    let before = connection.total_changes();
    let report = command(&[])?.preview::<ConservativePermissions>(connection)?;
    assert!(!report.applied);
    assert!(report
        .sessions
        .iter()
        .any(|row| row.session == old && row.disposition == CleanupDisposition::Eligible));
    assert!(report
        .sessions
        .iter()
        .any(|row| row.session == done && row.disposition == CleanupDisposition::Eligible));
    for row in report.sessions {
        if row.session == old || row.session == done {
            assert_eq!(row.disposition, CleanupDisposition::Eligible);
        } else if [
            &parent, &child, &erased, &current, &recent, &active, &pending,
        ]
        .contains(&&row.session)
        {
            assert!(matches!(row.disposition, CleanupDisposition::Retained(_)));
        } else {
            return Err("unexpected session".into());
        }
    }
    assert_eq!(connection.total_changes(), before, "preview must not write");
    Ok(())
}

#[test]
fn public_preview_refuses_missing_owner_evidence() -> Result {
    let mut store = EventStore::open_in_memory()?;
    seed(&mut store, &Ids::default(), "ses_old", None, 10)?;
    assert!(matches!(
        command(&[])?.preview::<ConservativePermissions>(store.connection()),
        Err(CleanupError::Evidence(_))
    ));
    Ok(())
}

#[test]
fn public_preview_retains_the_sqlite_cause_for_unreadable_evidence() -> Result {
    use std::error::Error as _;
    let database = rusqlite::Connection::open_in_memory()?;
    let refusal = command(&[])?
        .preview::<ConservativePermissions>(&database)
        .err()
        .ok_or("accepted a database without events")?;
    let cause = refusal
        .source()
        .and_then(std::error::Error::source)
        .and_then(|source| source.downcast_ref::<rusqlite::Error>())
        .ok_or("SQLite cause lost from cleanup refusal")?;
    assert!(cause.to_string().contains("no such table: event"));
    assert_eq!(
        refusal.to_string(),
        format!("cleanup evidence is unavailable or incomplete: {cause}")
    );
    Ok(())
}

#[test]
fn public_preview_accepts_process_loss_disconnection_before_successor_execution() -> Result {
    let mut store = store()?;
    let ids = Ids::default();
    let session = seed(&mut store, &ids, "ses_process_loss", None, 10)?;
    let clock = Clock(20);
    let authorities = DeterministicAuthorities::new(&clock, &ids);
    let exec_1 = ExecutionId::new("exe_cut_by_crash").ok_or("exec_1")?;
    let exec_2 = ExecutionId::new("exe_successor").ok_or("exec_2")?;
    service_state::lifecycle::begin(&mut store, &authorities, &session, &exec_1)?;
    // Pre-existing ProcessLoss recovery records `disconnected/process-loss`
    // without an execution terminal before a successor execution starts.
    service_state::record(
        &mut store,
        &authorities,
        &session,
        &exec_1,
        service_state::State::described(
            service_state::Kind::Disconnected,
            service_state::Reason::ProcessLoss,
            "restarted",
            Some(service_state::Action::FollowUp),
        ),
        service_state::Change::Recover,
    )?;
    service_state::lifecycle::begin(&mut store, &authorities, &session, &exec_2)?;
    service_state::lifecycle::settle(
        &mut store,
        &authorities,
        &session,
        &exec_2,
        execution::Outcome::Succeeded,
    )?;
    let report = command(&[])?.preview::<ConservativePermissions>(store.connection())?;
    let decision = report
        .sessions
        .iter()
        .find(|row| row.session == session)
        .ok_or("session missing from cleanup report")?;
    assert!(
        matches!(decision.disposition, CleanupDisposition::Retained(_)),
        "expected conservative retention without overlapping-start refusal: {decision:?}"
    );
    Ok(())
}

#[test]
fn public_preview_reads_a_store_the_retired_mail_consumer_wrote() -> Result {
    use grapt_store::mailbox::remote::progress::RecordMailPage;
    use grapt_store::{MailBindingExpectation, RemoteMailboxInput, RemoteMailboxScope};
    use grapt_types::remote_mail::progress::MailTransportVersion;
    use grapt_types::remote_mail::*;
    let mut store = store()?;
    let session = seed(&mut store, &Ids::default(), "ses_retired_mail", None, 10)?;
    let key = grapt_types::InstructionKey::new("stateengine-identity").ok_or("key")?;
    let binding = r#"{"scope":"project","project_id":"prj_cleanup","agent_id":"coder"}"#;
    crate::instruction::InstructionService::put_entry(&mut store, &session, &key, binding, 11)?;
    let scope = RemoteMailboxScope {
        projects: ProjectPair::new(
            SourceProjectId::try_new("source")?,
            TargetProjectId::try_new("target")?,
        ),
        principal: SourcePrincipalId::try_new("coder")?,
        recipient: grapt_types::SeatRecipientId::try_new("coder")?,
    };
    let cursor = ExclusiveSourceCursor::try_new("cursor-wake")?;
    let wake = RemoteMailboxInput {
        scope: scope.clone(),
        protocol: grapt_types::ProtocolVersion::new("remote-seat-mail-transport/v1")
            .ok_or("protocol")?,
        source_message: RemoteMailboxMessageId::try_new("wake")?,
        source_binding: SourceBindingId::try_new("binding")?,
        source_cursor: cursor.clone(),
        sender: SourcePrincipalId::try_new("pilot")?,
        kind: grapt_types::SeatMessageKind::Handoff,
        body: grapt_types::MailboxBody::new("Mail that woke the Session.")?,
        source_created: SourceTimestamp::try_new("2026-10-13T00:00:00.000Z")?,
        refs: Vec::new(),
        supersedes: None,
        superseded_by: None,
        archive: SourceArchiveDisposition::Active,
        attention: MailAttention::Wake,
    };
    // What the retired consumer left: a recorded page, its remote mailbox row,
    // and the wake that row started, held by a stop.
    store.prepare_remote_mail_progress(&scope, MailTransportVersion::V2)?;
    let acks = store.record_remote_mail_page(RecordMailPage {
        scope: &scope,
        protocol: MailTransportVersion::V2,
        previous: None,
        checkpoint: &cursor,
        messages: std::slice::from_ref(&wake),
        gaps: &[],
        decode_failures: &[],
        created_ms: 12,
    })?;
    for ack in &acks {
        store.settle_remote_mailbox_delivery(&scope, ack, None)?;
    }
    let claim = store
        .prepare_remote_mail_wake(
            &session,
            &scope,
            MailBindingExpectation::new(key, binding.into())?,
            grapt_types::MailboxCursor::START,
        )?
        .claim
        .ok_or("the recorded mail offered no wake")?;
    let mut inbox = Inbox::new(store)?;
    record_retired_mail_wake(inbox.store_mut(), &claim, &session, "wake", 13)?;
    inbox.hold_native_mail_wakes(&session, 14)?;
    let connection = inbox.store().connection();
    for kind in [
        "session.native-mail-state.1",
        "session.input.native-wake-held.1",
        "mail.page.recorded.1",
    ] {
        let present: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM event WHERE type = ?1)",
            [kind],
            |row| row.get(0),
        )?;
        assert!(present, "{kind} was not seeded");
    }
    let report = command(&[])?.preview::<ConservativePermissions>(connection)?;
    let decision = report
        .sessions
        .iter()
        .find(|row| row.session == session)
        .ok_or("session missing from cleanup report")?;
    // The held wake is still pending work, so cleanup keeps the Session.
    assert!(
        matches!(decision.disposition, CleanupDisposition::Retained(_)),
        "{decision:?}"
    );
    Ok(())
}
