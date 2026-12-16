//! Offline, conservative session-retention cleanup, not physical erasure.
//!
//! Product adapter binding [`grapt_session::cleanup`] to product controller
//! election locking (`root/registration`) and `grapt-permission` history
//! folding. See `docs/session-cleanup.md`.

use std::path::Path;

use grapt_permission::{PermissionEvent, PermissionFold};
use grapt_service::{ElectedControllerAuthority, LockAttemptPolicy};
use grapt_session::cleanup::PermissionEvidence;
pub use grapt_session::cleanup::{
    CleanupDisposition, CleanupError, CleanupReport, EvidenceError, RetentionReason,
    SessionDecision,
};
use grapt_store::commit_projection::ProjectionConnection;
use grapt_types::{ClockAuthority, IdAuthority, SessionId, Timestamp};
use serde_json::Value;

#[derive(Default)]
struct ProductPermissionEvidence(PermissionFold);

impl PermissionEvidence for ProductPermissionEvidence {
    fn observe(&mut self, name: &str, version: u32, data: &Value) -> Result<(), EvidenceError> {
        let event = PermissionEvent::decode(name, version, data)
            .map_err(EvidenceError::decoded)?
            .ok_or(EvidenceError::Missing("permission fact"))?;
        self.0.apply(event);
        Ok(())
    }

    fn unresolved(&self) -> Result<bool, EvidenceError> {
        if !self.0.violations.is_empty() || !self.0.unmatched_references.is_empty() {
            return Err(EvidenceError::IncompleteOrContradictoryWorkHistory);
        }
        let outcome = self.0.outcome();
        Ok(outcome.still_issued != 0 || outcome.still_suspended != 0)
    }
}

/// Arguments after the cleanup subcommand (no executable or subcommand name).
#[derive(Debug, Clone)]
pub struct CleanupCommand {
    inner: grapt_session::cleanup::CleanupCommand,
}

impl CleanupCommand {
    /// Requires explicit service, cutoff (Unix milliseconds), and current-session
    /// exclusion. Unknown/duplicate options and positional arguments refuse.
    pub fn parse<I, S>(argv: I) -> Result<Self, CleanupError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Ok(Self {
            inner: grapt_session::cleanup::CleanupCommand::parse(argv)?,
        })
    }

    pub fn service(&self) -> &Path {
        self.inner.service()
    }

    pub fn cutoff(&self) -> Timestamp {
        self.inner.cutoff()
    }

    pub fn current_session(&self) -> &SessionId {
        self.inner.current_session()
    }

    pub fn applies(&self) -> bool {
        self.inner.applies()
    }

    /// Diagnostic preview on a caller-owned connection, with no writes or locks.
    /// This is NOT deletion authority or a live-runtime inactivity check. `run`
    /// always takes its own locked, read-only snapshot before applying anything.
    pub fn preview(
        &self,
        connection: &ProjectionConnection,
    ) -> Result<CleanupReport, CleanupError> {
        self.inner.preview::<ProductPermissionEvidence>(connection)
    }

    /// Run synchronously before any normal startup side effects. `engine_version`
    /// is the install's declared build identity, not the crate version. Dry-run
    /// never opens a writable DB. Apply uses only existing-store OpenReady and
    /// the session owner's tombstone API; it never initializes or migrates.
    pub fn run(
        &self,
        engine_version: &str,
        clock: &dyn ClockAuthority,
        ids: &dyn IdAuthority,
    ) -> Result<CleanupReport, CleanupError> {
        self.inner.run_with_lock::<ProductPermissionEvidence, _, _>(
            engine_version,
            clock,
            ids,
            |root| {
                let policy = LockAttemptPolicy::new(3)
                    .ok_or_else(|| CleanupError::Refused("invalid lock budget".into()))?;
                ElectedControllerAuthority::acquire(root.join("registration"), policy)
                    .map_err(|error| CleanupError::RefusedSource(Box::new(error)))
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_session::{create_session, execution, SessionListProjector, SessionSeed};
    use grapt_store::{AggregateId, AppendInput, EventStore, OwnedOpenAuthority};
    use grapt_types::{DeterministicAuthorities, EventVersion, ExecutionId, IdToken, ProjectId};
    use std::cell::Cell;

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[derive(Debug)]
    struct Clock(i64);
    impl ClockAuthority for Clock {
        fn now(&self) -> Timestamp {
            Timestamp::from_millis(self.0)
        }
    }

    #[derive(Debug, Default)]
    struct Ids(Cell<u32>);
    impl IdAuthority for Ids {
        fn mint(&self) -> IdToken {
            self.0.set(self.0.get() + 1);
            IdToken::new(format!("prod_cleanup_{}", self.0.get())).unwrap_or_else(|| unreachable!())
        }
    }

    fn init_tables(store: &mut EventStore) -> Result {
        let tx = store.governed_transaction()?;
        grapt_session::instruction::InstructionService::ensure_tables_within(&tx)?;
        grapt_store::form::FormService::initialize_within(&tx)?;
        grapt_store::shell_schema::initialize_within(&tx).map_err(|error| error.to_string())?;
        grapt_session::subagent::service::ensure_schema_within(&tx)?;
        tx.commit()?.discard();
        Ok(())
    }

    fn seed(store: &mut EventStore, ids: &Ids, id: &str, time: i64) -> Result<SessionId> {
        let seed = SessionSeed::new(
            ProjectId::new("prj_cleanup").ok_or("project")?,
            "/cleanup-fixture",
            "Cleanup fixture",
        )?
        .with_requested_id(id.parse()?)?;
        Ok(create_session(
            store,
            &DeterministicAuthorities::new(&Clock(time), ids),
            &seed,
            &mut [&mut SessionListProjector],
        )?
        .session)
    }

    #[test]
    fn offline_election_lock_refuses_cleanup_until_released() -> Result {
        let dir = tempfile::tempdir()?;
        let database = dir.path().join("database.sqlite3");
        let ids = Ids::default();
        let mut owned = EventStore::open_owned_with_authorities(
            &database,
            "cleanup-lock-test",
            OwnedOpenAuthority::Initialize,
            &Clock(1),
            &ids,
        )?;
        init_tables(owned.store_mut())?;
        let old = seed(owned.store_mut(), &ids, "ses_old", 10)?;
        let current = seed(owned.store_mut(), &ids, "ses_current", 10)?;
        drop(owned);
        let cmd = CleanupCommand::parse([
            "--service",
            dir.path().to_str().ok_or("UTF-8 path")?,
            "--cutoff",
            "100",
            "--current-session",
            current.as_str(),
            "--apply",
        ])?;
        let guard = ElectedControllerAuthority::acquire(
            dir.path().join("registration"),
            LockAttemptPolicy::new(1).ok_or("policy")?,
        )?;
        assert!(matches!(
            cmd.run("cleanup-lock-test", &Clock(200), &ids),
            Err(CleanupError::RefusedSource(_))
        ));
        drop(guard);
        let applied = cmd.run("cleanup-lock-test", &Clock(200), &ids)?;
        assert!(applied.applied);
        assert!(applied
            .sessions
            .iter()
            .any(|row| row.session == old && row.disposition == CleanupDisposition::Tombstoned));
        Ok(())
    }

    #[test]
    fn product_permission_evidence_folds_pending_and_replied_permissions() -> Result {
        let mut store = EventStore::open_in_memory()?;
        init_tables(&mut store)?;
        let ids = Ids::default();
        let pending = seed(&mut store, &ids, "ses_perm_pending", 10)?;
        let settled = seed(&mut store, &ids, "ses_perm_settled", 10)?;
        let auth = DeterministicAuthorities::new(&Clock(20), &ids);
        let v1 = EventVersion::new(1).ok_or("version")?;
        for (session, exec_name, reply) in [(&pending, "exe_p", false), (&settled, "exe_s", true)] {
            let exec = ExecutionId::new(exec_name).ok_or("execution")?;
            execution::begin(&mut store, &auth, session, &exec)?;
            let aggregate = AggregateId::Session(session.clone());
            let writer = store.fencing_token(&aggregate)?;
            let tx = store.governed_transaction()?;
            let ask = serde_json::json!({
                "id": format!("per_{exec_name}"),
                "sessionID": session.as_str(),
                "action": "bash",
            });
            EventStore::append_within(
                &tx,
                AppendInput {
                    id: &format!("evt_ask_{exec_name}").parse()?,
                    aggregate: aggregate.clone(),
                    writer,
                    kind_name: "permission.asked",
                    version: v1,
                    created_ms: 20,
                    data: &ask,
                },
                &mut [],
            )?;
            if reply {
                let rep = serde_json::json!({
                    "requestID": format!("per_{exec_name}"),
                    "sessionID": session.as_str(),
                    "reply": "once",
                });
                EventStore::append_within(
                    &tx,
                    AppendInput {
                        id: &format!("evt_rep_{exec_name}").parse()?,
                        aggregate,
                        writer,
                        kind_name: "permission.replied",
                        version: v1,
                        created_ms: 21,
                        data: &rep,
                    },
                    &mut [],
                )?;
            }
            tx.commit()?.discard();
            execution::settle(
                &mut store,
                &auth,
                session,
                &exec,
                execution::Outcome::Succeeded,
            )?;
        }
        let root = std::env::current_dir()?;
        let cmd = CleanupCommand::parse([
            "--service",
            root.to_str().ok_or("UTF-8 root")?,
            "--cutoff",
            "100",
            "--current-session",
            "ses_current",
        ])?;
        let report = cmd.preview(store.connection())?;
        assert!(report.sessions.iter().any(|row| row.session == pending
            && row.disposition == CleanupDisposition::Retained(RetentionReason::UnresolvedWork)));
        assert!(report
            .sessions
            .iter()
            .any(|row| row.session == settled && row.disposition == CleanupDisposition::Eligible));
        Ok(())
    }

    fn append_permission_rows(
        store: &mut EventStore,
        ids: &Ids,
        sid: &str,
        eid: &str,
        rows: &[(&str, serde_json::Value)],
    ) -> Result<SessionId> {
        let v1 = EventVersion::new(1).ok_or("version")?;
        let session = seed(store, ids, sid, 10)?;
        let auth = DeterministicAuthorities::new(&Clock(20), ids);
        let exec = ExecutionId::new(eid).ok_or("execution")?;
        execution::begin(store, &auth, &session, &exec)?;
        let aggregate = AggregateId::Session(session.clone());
        let writer = store.fencing_token(&aggregate)?;
        let tx = store.governed_transaction()?;
        for (idx, (kind_name, data)) in rows.iter().enumerate() {
            EventStore::append_within(
                &tx,
                AppendInput {
                    id: &format!("evt_{eid}_{idx}").parse()?,
                    aggregate: aggregate.clone(),
                    writer,
                    kind_name,
                    version: v1,
                    created_ms: 20 + idx as i64,
                    data,
                },
                &mut [],
            )?;
        }
        tx.commit()?.discard();
        execution::settle(store, &auth, &session, &exec, execution::Outcome::Succeeded)?;
        Ok(session)
    }

    #[test]
    fn product_permission_evidence_fails_closed_on_malformed_contradictory_suspended_and_unknown(
    ) -> Result {
        let root = std::env::current_dir()?;
        let cmd = CleanupCommand::parse([
            "--service",
            root.to_str().ok_or("UTF-8 root")?,
            "--cutoff",
            "100",
            "--current-session",
            "ses_current",
        ])?;

        // 1. Malformed permission payload -> EvidenceError::Decode
        let mut malformed = EventStore::open_in_memory()?;
        init_tables(&mut malformed)?;
        append_permission_rows(
            &mut malformed,
            &Ids::default(),
            "ses_perm_bad",
            "exe_bad",
            &[(
                "permission.asked",
                serde_json::json!({"sessionID": "ses_perm_bad"}),
            )],
        )?;
        assert!(matches!(
            cmd.preview(malformed.connection()),
            Err(CleanupError::Evidence(EvidenceError::Decode(_)))
        ));

        // 2. Unmatched reply -> EvidenceError::IncompleteOrContradictoryWorkHistory
        let mut unmatched = EventStore::open_in_memory()?;
        init_tables(&mut unmatched)?;
        append_permission_rows(
            &mut unmatched,
            &Ids::default(),
            "ses_perm_unmatched",
            "exe_unmatched",
            &[(
                "permission.replied",
                serde_json::json!({"requestID": "per_missing", "sessionID": "ses_perm_unmatched", "reply": "once"}),
            )],
        )?;
        assert!(matches!(
            cmd.preview(unmatched.connection()),
            Err(CleanupError::Evidence(
                EvidenceError::IncompleteOrContradictoryWorkHistory
            ))
        ));

        // 3. Suspended permission -> Retained(UnresolvedWork); unfamiliar permission kind -> Retained(UnfamiliarOrWorkEvidence)
        let mut retained = EventStore::open_in_memory()?;
        init_tables(&mut retained)?;
        let ids = Ids::default();
        let suspended = append_permission_rows(
            &mut retained,
            &ids,
            "ses_perm_susp",
            "exe_susp",
            &[
                (
                    "permission.asked",
                    serde_json::json!({"id": "per_s", "sessionID": "ses_perm_susp", "action": "bash"}),
                ),
                (
                    "permission.suspended",
                    serde_json::json!({"requestID": "per_s", "sessionID": "ses_perm_susp", "reason": "process-loss"}),
                ),
            ],
        )?;
        let unknown = append_permission_rows(
            &mut retained,
            &ids,
            "ses_perm_unk",
            "exe_unk",
            &[(
                "permission.rule.revoked",
                serde_json::json!({"sessionID": "ses_perm_unk"}),
            )],
        )?;
        let report = cmd.preview(retained.connection())?;
        assert!(report.sessions.iter().any(|row| row.session == suspended
            && row.disposition == CleanupDisposition::Retained(RetentionReason::UnresolvedWork)));
        assert!(report.sessions.iter().any(|row| row.session == unknown
            && row.disposition
                == CleanupDisposition::Retained(RetentionReason::UnfamiliarOrWorkEvidence)));
        assert!(matches!(
            ProductPermissionEvidence::default().observe(
                "permission.future",
                1,
                &serde_json::json!({}),
            ),
            Err(EvidenceError::Decode(_))
        ));
        Ok(())
    }
}
