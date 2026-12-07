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
