use std::error::Error;

use grapt_store::{AggregateId, EventStore, WriteError};
use grapt_types::{
    ClockAuthority, DeterministicAuthorities, ExecutionId, IdAuthority, IdToken, ProjectId,
    Timestamp,
};

use crate::config_binding::{self, ConfigBinding, ConfigBindingError};
use crate::inbox::{user_image_references, ImageReferenceError};
use crate::{create_session, execution, service_state, SessionSeed};

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn config_read_distinguishes_sqlite_json_and_bounds() -> TestResult {
    let db = rusqlite::Connection::open_in_memory()?;
    let session = "ses_error_test".parse()?;
    let Err(error @ ConfigBindingError::Read(_)) = config_binding::read(&db, &session) else {
        return Err("missing SQLite table was not a read failure".into());
    };
    assert!(error
        .source()
        .is_some_and(|error| error.is::<rusqlite::Error>()));
    assert_eq!(error.to_string(), "Session config binding cannot be read");

    db.execute_batch(
        "CREATE TABLE event (aggregate_family TEXT, aggregate_id TEXT, type TEXT, seq INTEGER, data TEXT);
         INSERT INTO event VALUES ('session', 'ses_error_test', 'session.config.bound.1', 1, '{invalid');",
    )?;
    let Err(error @ ConfigBindingError::Decode(_)) = config_binding::read(&db, &session) else {
        return Err("invalid JSON was not a decode failure".into());
    };
    assert!(error
        .source()
        .is_some_and(|error| error.is::<serde_json::Error>()));
    assert_eq!(error.to_string(), "Session config binding is corrupt");

    db.execute("UPDATE event SET data = hex(zeroblob(16385))", [])?;
    let Err(error @ ConfigBindingError::ReadBound) = config_binding::read(&db, &session) else {
        return Err("the read did not enforce the binding bound".into());
    };
    assert!(error.source().is_none());
    assert_eq!(
        error.to_string(),
        "Session config binding exceeds its byte bound"
    );
    Ok(())
}

#[test]
fn invalid_image_references_and_capacity_have_distinct_refusals() -> TestResult {
    let invalid = serde_json::json!({"userImages": {"version": 2, "artifacts": []}});
    let Err(error @ ImageReferenceError::UnsupportedVersion) =
        user_image_references(Some(&invalid))
    else {
        return Err("unsupported user image metadata was not refused".into());
    };
    assert!(error.source().is_none());
    assert_eq!(error.to_string(), "user image metadata version is invalid");

    let over_capacity =
        serde_json::json!({"userImages": {"version": 1, "artifacts": [{},{},{},{},{}]}});
    let Err(error @ ImageReferenceError::CountBound) = user_image_references(Some(&over_capacity))
    else {
        return Err("image count did not reach the capacity refusal".into());
    };
    assert!(error.source().is_none());
    assert_eq!(error.to_string(), "user image count exceeds its bound");
    Ok(())
}

#[derive(Debug)]
struct TestAuthority(&'static str);

impl ClockAuthority for TestAuthority {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(42)
    }
}

impl IdAuthority for TestAuthority {
    fn mint(&self) -> IdToken {
        match IdToken::new(self.0) {
            Some(token) => token,
            None => panic!("test authority requires a nonempty token"),
        }
    }
}

#[test]
fn config_write_exposes_the_original_store_refusal() -> TestResult {
    let mut store = EventStore::open_in_memory()?;
    let authority = TestAuthority("config_error_test");
    let authorities = DeterministicAuthorities::new(&authority, &authority);
    let session = "ses_fenced".parse()?;
    let binding = ConfigBinding {
        path: "/config/settings".to_owned(),
        project: grapt_types::remote_mail::SourceProjectId::try_new("test-project")?,
        agent: grapt_types::remote_mail::SourcePrincipalId::try_new("test-agent")?,
    };
    let Err(error @ ConfigBindingError::Write(_)) =
        config_binding::bind(&mut store, &authorities, &session, binding)
    else {
        return Err("write without an elected session writer was not refused".into());
    };
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<WriteError>());
    assert!(matches!(source, Some(WriteError::NotElected { .. })));
    assert_eq!(
        error.to_string(),
        "this store instance holds no elected writer epoch for session:ses_fenced; call elect_writer first"
    );
    Ok(())
}

#[test]
fn lifecycle_hook_retains_io_and_rolls_back_before_returning() -> TestResult {
    let mut store = EventStore::open_in_memory()?;
    let create = TestAuthority("create_for_hook");
    let seed = SessionSeed::new(ProjectId::new("test").ok_or("project")?, "/work", "Test")?;
    let session = create_session(
        &mut store,
        &DeterministicAuthorities::new(&create, &create),
        &seed,
        &mut [],
    )?
    .session;
    store.fencing_token(&AggregateId::Session(session.clone()))?;
    let execute = TestAuthority("execution_for_hook");
    let authorities = DeterministicAuthorities::new(&execute, &execute);
    let execution = ExecutionId::new("exe_hook_failure").ok_or("execution")?;
    let directory = tempfile::tempdir()?;
    let missing = directory.path().join("absent");

    let Err(error @ service_state::ServiceStateError::CommitHook(_)) =
        service_state::lifecycle::record_with(
            &mut store,
            &authorities,
            &session,
            &execution,
            execution::Change::Start,
            |_, _| Ok(std::fs::read(missing)?),
        )
    else {
        return Err("I/O failure in the commit hook was not propagated".into());
    };
    let io = error
        .source()
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .ok_or("commit-hook source was not an I/O error")?;
    assert_eq!(io.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(error.to_string(), io.to_string());
    assert!(execution::read(store.connection(), &session, &execution)?.is_empty());
    Ok(())
}

#[cfg(feature = "subagent")]
#[test]
fn subagent_mail_reconciliation_keeps_the_inbox_and_sqlite_causes() -> TestResult {
    use crate::inbox::operation_mail::OperationMailError;
    use crate::subagent::{service::reconcile_mail_on, DeliveryLimits, SubagentError};

    let mut store = EventStore::open_in_memory()?;
    let session = "ses_mail_error_test".parse()?;
    let limits = DeliveryLimits::new(8, 1024).ok_or("limits")?;
    let Err(error @ SubagentError::MailPresentation(_)) =
        reconcile_mail_on(&mut store, &session, limits, &|| false)
    else {
        return Err("missing inbox table did not refuse mail reconciliation".into());
    };
    let inbox = error
        .source()
        .and_then(|source| source.downcast_ref::<OperationMailError>())
        .ok_or("mail reconciliation lost the inbox error")?;
    assert!(matches!(inbox, OperationMailError::Sqlite(_)));
    let sqlite = inbox
        .source()
        .and_then(|source| source.downcast_ref::<rusqlite::Error>())
        .ok_or("the inbox error lost the SQLite error")?;
    assert_eq!(
        error.to_string(),
        format!("agent mail presentation: {sqlite}")
    );
    Ok(())
}

#[test]
fn bounded_execution_and_status_reads_report_invalid_fields() -> TestResult {
    use rusqlite::{params, types::Type, Error::InvalidColumnType};

    let db = rusqlite::Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE event (id TEXT, aggregate_family TEXT, aggregate_id TEXT,
                             seq INTEGER, created INTEGER, type TEXT, data TEXT);",
    )?;
    let session = "ses_bounded".parse()?;
    let execution = ExecutionId::new("exe_bounded").ok_or("execution")?;
    let oversized_id = "x".repeat(257);
    db.execute(
        "INSERT INTO event VALUES (?1, 'session', 'ses_bounded', 1, 1, 'session.created.1', '{}')",
        [&oversized_id],
    )?;
    let Err(error @ service_state::ServiceStateError::InvalidUnstartedField(_)) =
        service_state::read(&db, &session)
    else {
        return Err("oversized seed ID was not classified as an invalid field".into());
    };
    let column_error = InvalidColumnType(
        0,
        "CASE WHEN length(CAST(id AS BLOB)) <= 256 THEN id END".into(),
        Type::Null,
    );
    assert_eq!(
        error.to_string(),
        format!("session status source is unavailable: {column_error}")
    );

    db.execute(
        "INSERT INTO event VALUES (?1, 'session', 'ses_bounded', 2, 2, 'session.execution.started.1', ?2)",
        params![oversized_id, serde_json::json!({"sessionID": "ses_bounded", "executionID": "exe_bounded"}).to_string()],
    )?;
    let Err(error @ execution::ExecutionError::InvalidStoredField(_)) =
        execution::read(&db, &session, &execution)
    else {
        return Err("oversized execution ID was not classified as an invalid field".into());
    };
    assert_eq!(error.to_string(), column_error.to_string());
    let Err(service_state::ServiceStateError::InvalidCurrentField(_)) =
        service_state::read(&db, &session)
    else {
        return Err("oversized owner ID was not classified as an invalid field".into());
    };

    db.execute(
        "UPDATE event SET id='evt_bounded', data=?1 WHERE seq=2",
        [serde_json::json!({"sessionID": "ses_bounded", "executionID": "exe_bounded", "padding": "x".repeat(4096)}).to_string()],
    )?;
    assert!(matches!(
        execution::read(&db, &session, &execution),
        Err(execution::ExecutionError::InvalidStoredField(
            InvalidColumnType(4, _, Type::Null)
        ))
    ));
    assert!(matches!(
        service_state::read(&db, &session),
        Err(service_state::ServiceStateError::InvalidCurrentField(
            InvalidColumnType(9, _, Type::Null)
        ))
    ));
    Ok(())
}

fn append_refusal(
    store: &mut EventStore,
    kind: &str,
    version: u32,
    data: serde_json::Value,
    projector: &mut dyn grapt_store::Projector,
) -> Result<WriteError, Box<dyn Error>> {
    let aggregate = AggregateId::Session("ses_projection_error".parse()?);
    store.elect_writer(&aggregate)?;
    let writer = store.fencing_token(&aggregate)?;
    store
        .append(
            grapt_store::AppendInput {
                id: &"evt_projection_error".parse()?,
                aggregate,
                writer,
                kind_name: kind,
                version: grapt_types::EventVersion::new(version).ok_or("event version")?,
                created_ms: 42,
                data: &data,
            },
            &mut [projector],
        )
        .err()
        .ok_or_else(|| "projection unexpectedly committed".into())
}

fn has_cause<T: Error + 'static>(error: &dyn Error) -> bool {
    let mut source = error.source();
    while let Some(error) = source {
        if error.is::<T>() {
            return true;
        }
        source = error.source();
    }
    false
}

#[test]
fn missing_inbox_projection_table_is_a_public_append_storage_failure() -> TestResult {
    let mut store = EventStore::open_in_memory()?;
    crate::inbox::Inbox::ensure_tables(store.connection())?;
    let tx = store.governed_transaction()?;
    tx.execute_batch("DROP TABLE session_pending")?;
    tx.commit()?.discard();
    let error = append_refusal(
        &mut store,
        "session.compaction.admitted",
        1,
        serde_json::json!({"sessionID":"ses_projection_error","inputID":"msg_compaction"}),
        &mut crate::inbox::InboxProjector,
    )?;
    assert!(error.is_storage_failure(), "{error}");
    assert!(has_cause::<rusqlite::Error>(&error));
    Ok(())
}

#[test]
fn missing_list_projection_table_is_a_public_append_storage_failure() -> TestResult {
    let mut store = EventStore::open_in_memory()?;
    let tx = store.governed_transaction()?;
    tx.execute_batch("DROP TABLE session_list_projection")?;
    tx.commit()?.discard();
    let error = append_refusal(
        &mut store,
        "session.created",
        1,
        serde_json::json!({
            "sessionID":"ses_projection_error",
            "info":{"id":"ses_projection_error","projectID":"test","directory":"/work",
                "title":"test","time":{"updated":42}}
        }),
        &mut crate::SessionListProjector,
    )?;
    assert!(error.is_storage_failure(), "{error}");
    assert!(has_cause::<rusqlite::Error>(&error));
    assert!(error.to_string().contains("project session.created: "));
    Ok(())
}

#[test]
fn instruction_projector_exposes_the_cache_parse_cause_without_blame_on_storage() -> TestResult {
    use crate::instruction::{InstructionError, InstructionProjector, InstructionService};

    let mut store = EventStore::open_in_memory()?;
    InstructionService::ensure_tables(&mut store)?;
    let tx = store.governed_transaction()?;
    tx.execute(
        "INSERT INTO instruction_state VALUES ('ses_projection_error', 0, 0, '{broken', '{}')",
        [],
    )?;
    tx.commit()?.discard();
    let error = append_refusal(
        &mut store,
        "session.moved",
        1,
        serde_json::json!({"sessionID":"ses_projection_error","location":{"directory":"/work"}}),
        &mut InstructionProjector,
    )?;
    assert!(!error.is_storage_failure(), "{error}");
    assert!(
        error.source().is_some_and(|source| matches!(
            source.downcast_ref::<InstructionError>(),
            Some(InstructionError::CacheJson {
                field: "initial_values",
                ..
            })
        )),
        "{error}"
    );
    assert!(has_cause::<serde_json::Error>(&error));
    Ok(())
}
