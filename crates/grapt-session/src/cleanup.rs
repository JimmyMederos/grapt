//! Offline, conservative session-retention cleanup, not physical erasure.
//!
//! Dispatch before product/platform startup. The caller holds the offline
//! registration election authority for the entire run; independent raw SQLite
//! writers are outside this coordination model. See `docs/session-cleanup.md`.
//!
//! Newest-activity/current-session cleanup rules, modified by Grapt.
//! Copyright 2023-2026 SpaceXAI; licensed under Apache-2.0.
//! Upstream revision and modification details: notices/10-adoptions/cleanup-stale-sessions.md.

mod error;
mod evidence;
mod receipts;
mod tables;
#[cfg(all(test, feature = "subagent"))]
mod tests;
#[cfg(all(test, feature = "subagent"))]
mod worked_tests;

use std::error::Error;
use std::path::{Path, PathBuf};

pub use error::EvidenceError;

use grapt_store::commit_projection::ProjectionConnection;
use grapt_store::read_snapshot::ReadSnapshotError;
use grapt_store::{
    preflight_metadata_read_only, EventLog, EventStore, OwnedEventStore, OwnedOpenAuthority,
    StoreReadiness,
};
use grapt_types::{ClockAuthority, DeterministicAuthorities, IdAuthority, SessionId, Timestamp};
use serde_json::Value;

/// Narrow seam for folding permission-event history during session cleanup
/// without coupling `grapt-session` to `grapt-permission`.
pub trait PermissionEvidence: Default {
    /// Decode and fold one permission event row (`PermissionAskedV1..`,
    /// `PermissionRepliedV1..`, `PermissionSuspendedV1`, `PermissionCancelledV1`).
    fn observe(&mut self, name: &str, version: u32, data: &Value) -> Result<(), EvidenceError>;

    /// Return `Ok(true)` if any permission request remains unresolved (issued or
    /// suspended), `Ok(false)` if all are terminal, or
    /// `Err(EvidenceError::IncompleteOrContradictoryWorkHistory)` when the fold
    /// observed contract violations or unmatched references.
    fn unresolved(&self) -> Result<bool, EvidenceError>;
}

/// Arguments after the cleanup subcommand (no executable or subcommand name).
#[derive(Debug, Clone)]
pub struct CleanupCommand {
    service: PathBuf,
    cutoff: Timestamp,
    current: SessionId,
    apply: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetentionReason {
    CurrentSession,
    NotOld,
    Deleted,
    Family,
    IncompleteExecution,
    UnresolvedWork,
    UnfamiliarOrWorkEvidence,
    OperationalEvidence,
    UnattributedWork,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupDisposition {
    Eligible,
    Retained(RetentionReason),
    Tombstoned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDecision {
    pub session: SessionId,
    pub last_event_ms: i64,
    pub disposition: CleanupDisposition,
}

/// No transcript text, raw payloads, or credentials enter the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupReport {
    pub applied: bool,
    pub sessions: Vec<SessionDecision>,
}

#[derive(Debug, thiserror::Error)]
pub enum CleanupError {
    #[error("invalid cleanup arguments: {0}")]
    Arguments(String),
    #[error("cleanup refused: {0}")]
    Refused(String),
    #[error("cleanup refused: {0}")]
    RefusedSource(#[source] Box<dyn Error + Send + Sync>),
    #[error("cleanup evidence is unavailable or incomplete: {0}")]
    Evidence(#[source] EvidenceError),
    #[error("cleanup evidence is unavailable or incomplete: {0}")]
    Snapshot(#[from] ReadSnapshotError),
    /// Each tombstone is its own durable commit; a later error cannot undo it.
    #[error("cleanup stopped at {session}: {reason}; earlier tombstones remain committed")]
    Apply {
        session: SessionId,
        tombstoned: Vec<SessionId>,
        #[source]
        reason: Box<dyn Error + Send + Sync>,
    },
}

impl CleanupCommand {
    /// Requires explicit service, cutoff (Unix milliseconds), and current-session
    /// exclusion. Unknown/duplicate options and positional arguments refuse.
    pub fn parse<I, S>(argv: I) -> Result<Self, CleanupError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut service = None;
        let mut cutoff = None;
        let mut current = None;
        let mut apply = false;
        let mut argv = argv.into_iter();
        let bad = |message: &str| CleanupError::Arguments(message.to_owned());
        let mut count = 0;
        while let Some(option) = argv.next() {
            count += 1;
            if count > 4 {
                return Err(bad("too many or duplicate options"));
            }
            let option = option.as_ref();
            if option == "--apply" {
                if apply {
                    return Err(bad("duplicate --apply"));
                }
                apply = true;
                continue;
            }
            if !matches!(
                option,
                "--service" | "--cutoff-ms" | "--cutoff" | "--current-session"
            ) {
                return Err(bad("unknown option or positional argument"));
            }
            let value = argv.next().ok_or_else(|| bad("option requires a value"))?;
            let value = value.as_ref();
            if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
                return Err(bad("empty, oversized, or control-bearing value"));
            }
            match option {
                "--service" if service.is_none() => {
                    let path = PathBuf::from(value);
                    if !path.is_absolute() {
                        return Err(bad("--service must be absolute"));
                    }
                    service = Some(path);
                }
                "--cutoff-ms" | "--cutoff" if cutoff.is_none() => {
                    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
                        return Err(bad("cutoff must be nonnegative Unix milliseconds"));
                    }
                    cutoff =
                        Some(Timestamp::from_millis(value.parse().map_err(|_| {
                            bad("cutoff exceeds the supported millisecond range")
                        })?));
                }
                "--current-session" if current.is_none() => {
                    current = Some(
                        value
                            .parse()
                            .map_err(|_| bad("invalid current SessionId"))?,
                    );
                }
                _ => return Err(bad("duplicate option")),
            }
        }
        Ok(Self {
            service: service.ok_or_else(|| bad("--service is required"))?,
            cutoff: cutoff.ok_or_else(|| bad("--cutoff-ms is required"))?,
            current: current.ok_or_else(|| bad("--current-session is required"))?,
            apply,
        })
    }

    pub fn service(&self) -> &Path {
        &self.service
    }

    pub fn cutoff(&self) -> Timestamp {
        self.cutoff
    }

    pub fn current_session(&self) -> &SessionId {
        &self.current
    }

    pub fn applies(&self) -> bool {
        self.apply
    }

    /// Diagnostic preview on a caller-owned connection, with no writes or locks.
    /// This is NOT deletion authority or a live-runtime inactivity check.
    /// Callers applying cleanup must first hold their offline registration lock
    /// and run a read-only snapshot pass before opening a writable store.
    pub fn preview<P: PermissionEvidence>(
        &self,
        connection: &ProjectionConnection,
    ) -> Result<CleanupReport, CleanupError> {
        scan::<P>(&evidence::Source::connection(connection), self).map_err(CleanupError::Evidence)
    }

    /// Run synchronously under a caller-supplied offline exclusion lock.
    /// `engine_version` is the install's declared build identity, not the crate
    /// version. Dry-run never opens a writable DB; apply validates cutoff and
    /// service root, holds the exclusion lock across preflight, read-only
    /// snapshot, OpenReady open, post-open re-scan, pre-delete record
    /// validation, and session-owner tombstoning.
    pub fn run_with_lock<P, G, F>(
        &self,
        engine_version: &str,
        clock: &dyn ClockAuthority,
        ids: &dyn IdAuthority,
        acquire_lock: F,
    ) -> Result<CleanupReport, CleanupError>
    where
        P: PermissionEvidence,
        F: FnOnce(&Path) -> Result<G, CleanupError>,
    {
        let (root, database) = self.validate_service_root(clock)?;
        let _offline = acquire_lock(&root)?;
        let report = self.run_read_only::<P>(&database)?;
        if !self.needs_apply(&report) {
            return Ok(report);
        }
        let mut owned = self.open_for_apply(&database, engine_version, clock, ids)?;
        // Owned-open may install auxiliary schemas. Inspect again, without
        // releasing the exclusion lock, and validate every record before the
        // first deletion so corrupt later candidates cannot cause a partial sweep.
        let report = self.preview::<P>(owned.store().connection())?;
        self.apply_report(owned.store_mut(), report, clock, ids)
    }

    fn validate_service_root(
        &self,
        clock: &dyn ClockAuthority,
    ) -> Result<(PathBuf, PathBuf), CleanupError> {
        if self.cutoff().as_millis() >= clock.now().as_millis() {
            return Err(CleanupError::Refused(
                "cutoff must be strictly in the past".into(),
            ));
        }
        let root = self.service().canonicalize().map_err(refused)?;
        let database = root.join("database.sqlite3");
        if !root.is_dir()
            || !std::fs::symlink_metadata(&database)
                .map_err(refused)?
                .is_file()
        {
            return Err(CleanupError::Refused(
                "service must contain a regular existing database".into(),
            ));
        }
        Ok((root, database))
    }

    /// Preflight readiness and classify every session via a bounded read-only
    /// snapshot. Callers must already hold the offline registration lock.
    fn run_read_only<P: PermissionEvidence>(
        &self,
        database: &Path,
    ) -> Result<CleanupReport, CleanupError> {
        // Cleanup validates every record before its first deletion, so the
        // ordinary open question is what it needs; a full page walk here would
        // only delay the operator, and the walk would not add a check the
        // evidence pass does not already make.
        match preflight_metadata_read_only(database) {
            StoreReadiness::Ready => {}
            other => {
                return Err(CleanupError::Refused(format!(
                    "existing ready store required: {other:?}"
                )))
            }
        }
        let log = EventLog::open_read_only(database).map_err(refused)?;
        log.read_snapshot(|snapshot| scan::<P>(&evidence::Source::snapshot(snapshot), self))?
            .map_err(CleanupError::Evidence)
    }

    /// True when `--apply` was requested and at least one session is eligible.
    fn needs_apply(&self, report: &CleanupReport) -> bool {
        self.applies()
            && report
                .sessions
                .iter()
                .any(|row| row.disposition == CleanupDisposition::Eligible)
    }

    /// Open an existing Ready store for applying tombstones. Never initializes
    /// or migrates; callers must hold the offline registration lock and recheck
    /// eligibility after open.
    fn open_for_apply(
        &self,
        database: &Path,
        engine_version: &str,
        clock: &dyn ClockAuthority,
        ids: &dyn IdAuthority,
    ) -> Result<OwnedEventStore, CleanupError> {
        if engine_version.trim().is_empty() {
            return Err(CleanupError::Refused(
                "declared build identity is required for apply".into(),
            ));
        }
        EventStore::open_owned_with_authorities(
            database,
            engine_version,
            OwnedOpenAuthority::OpenReady,
            clock,
            ids,
        )
        .map_err(refused)
    }

    /// Validate every eligible candidate record before the first deletion, then
    /// tombstone each eligible session through the session owner.
    fn apply_report(
        &self,
        store: &mut EventStore,
        mut report: CleanupReport,
        clock: &dyn ClockAuthority,
        ids: &dyn IdAuthority,
    ) -> Result<CleanupReport, CleanupError> {
        for row in &report.sessions {
            if row.disposition == CleanupDisposition::Eligible {
                crate::SessionStore::over(store)
                    .record(&row.session)
                    .map_err(|error| CleanupError::Evidence(error.into()))?;
            }
        }
        let authorities = DeterministicAuthorities::new(clock, ids);
        let mut tombstoned = Vec::new();
        for row in &mut report.sessions {
            if row.disposition != CleanupDisposition::Eligible {
                continue;
            }
            if let Err(error) = crate::tombstone_session(store, &authorities, &row.session) {
                return Err(CleanupError::Apply {
                    session: row.session.clone(),
                    tombstoned,
                    reason: Box::new(error),
                });
            }
            tombstoned.push(row.session.clone());
            row.disposition = CleanupDisposition::Tombstoned;
        }
        report.applied = true;
        Ok(report)
    }
}

/// Event-history evidence first, then the operational tables that can only
/// add retention, then one decision per session.
fn scan<P: PermissionEvidence>(
    source: &evidence::Source<'_>,
    command: &CleanupCommand,
) -> Result<CleanupReport, EvidenceError> {
    let mut sessions = evidence::gather::<P>(source, command)?;
    tables::protect(source, &mut sessions, command.cutoff().as_millis())?;
    Ok(evidence::decide(sessions, command))
}

fn refused(error: impl Error + Send + Sync + 'static) -> CleanupError {
    CleanupError::RefusedSource(Box::new(error))
}
