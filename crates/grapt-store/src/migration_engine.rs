//! Migration scaffolding — typed, backup-first, crash-safe, idempotent.
//!
//! Sequence law (mutation-free until the backup exists):
//! 1. READ-ONLY validation — epoch (foreign/corrupt refuses), duplicate
//!    supplied ids refuse, recorded ids unknown to this build refuse
//!    (a newer engine touched this database), pending list computed.
//! 2. Nothing pending → `AlreadyCurrent`, no backup churn.
//! 3. Consistent snapshot via the SQLite backup API (page-consistent under
//!    the source lock — never an unlocked raw file copy) to a CREATE-NEW
//!    unique destination; an existing rollback point is never overwritten.
//!    The backup is integrity-checked and fingerprinted.
//! 4. The FIRST transaction atomically: stamps the engine epoch (if oracle-era),
//!    creates the journal, applies migration #1, records it. Failure leaves
//!    epoch, schema, and journal untouched. Later migrations commit one
//!    transaction each (apply + record together): crash-resumable, never
//!    half-recorded.
//!
//! Rollback honesty (§G.4): the receipt is the artifact the R6 rehearsal
//! starts from — restore-from-backup (losing Rust-era data, recorded and
//! signed off) or forward re-export. Nothing here pretends a lossless
//! in-place downgrade exists.

use grapt_types::{BackupId, ClockAuthority, DatabaseFingerprint, MigrationId};
use rusqlite::{Connection, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(in crate::persistence) mod authority;
mod preflight_types;

pub use crate::persistence::migration_contract::{Migration, MigrationError};

/// Typed proof that a verified, consistent rollback point exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReceipt {
    pub id: BackupId,
    pub source: PathBuf,
    pub backup: PathBuf,
    pub bytes: u64,
    pub fingerprint: DatabaseFingerprint,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MigrationOutcome {
    /// Every supplied migration is already recorded; nothing ran, no backup.
    AlreadyCurrent,
    /// `applied` migrations ran, in order, behind a verified backup.
    Applied {
        applied: Vec<MigrationId>,
        backup: BackupReceipt,
    },
}

fn fingerprint(file: &std::fs::File) -> Result<(u64, DatabaseFingerprint), MigrationError> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1 << 16];
    let mut total = 0u64;
    loop {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, &mut buf, total)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, &mut buf, total)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let hex = format!("{:x}", hasher.finalize());
    let fingerprint = DatabaseFingerprint::new(hex)
        .ok_or_else(|| MigrationError::BackupIntegrity("empty fingerprint".into()))?;
    Ok((total, fingerprint))
}

/// Read-only validation: refuses before any mutation, computes the pending
/// list. The journal may legitimately be absent on an oracle-era database.
fn validate_and_plan(
    conn: &Connection,
    migrations: &[&dyn Migration],
) -> Result<Vec<usize>, MigrationError> {
    crate::epoch::validate_read_only(conn)?;

    let mut supplied = HashSet::new();
    for m in migrations {
        if !supplied.insert(m.id()) {
            return Err(MigrationError::DuplicateSupplied(m.id()));
        }
    }

    let journal_exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'rust_migration'",
        [],
        |r| r.get(0),
    )?;
    let mut recorded = HashSet::new();
    if journal_exists != 0 {
        let mut stmt = conn.prepare("SELECT id FROM rust_migration")?;
        let ids = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for id in ids {
            let id = id?;
            let id = MigrationId::new(id.clone()).ok_or_else(|| {
                MigrationError::BackupIntegrity(format!("empty journal id {id:?}"))
            })?;
            if !supplied.contains(&id) {
                return Err(MigrationError::UnknownRecorded(id));
            }
            recorded.insert(id);
        }
    }
    let pending = migrations
        .iter()
        .enumerate()
        .filter(|(_, m)| !recorded.contains(&m.id()))
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    for index in &pending {
        let migration = migrations[*index];
        migration
            .validate(conn)
            .map_err(|message| MigrationError::Failed {
                id: migration.id(),
                message: Box::new(message),
            })?;
    }
    Ok(pending)
}

/// Read-only migration planning for readiness surfaces: the same validation
/// and pending computation as the writer, with identities instead of indexes.
pub(in crate::persistence) fn plan_read_only(
    conn: &Connection,
    migrations: &[&dyn Migration],
) -> Result<Vec<MigrationId>, MigrationError> {
    validate_and_plan(conn, migrations).map(|pending| {
        pending
            .into_iter()
            .map(|index| migrations[index].id())
            .collect()
    })
}

fn verify_backup(path: &Path) -> Result<(u64, DatabaseFingerprint), MigrationError> {
    let backup = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let ok: String = backup.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if ok != "ok" {
        return Err(MigrationError::BackupIntegrity(ok));
    }
    drop(backup);
    fingerprint(&std::fs::File::open(path)?)
}

/// A marker is a row of the live database. Pin both files and the entire
/// row across classification, authorization and the first resumed commit.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecoveryEvidence {
    live: authority::DatabaseFileHandle,
    marker: crate::quarantine::MigrationQuarantine,
    path: PathBuf,
    backup: authority::DatabaseFileHandle,
    /// Present only when preflight ran uncapped full integrity verification;
    /// bounded/metadata preflights defer the uncapped check and digest to
    /// migration commit time so startup inspection stays bounded.
    digest: Option<DatabaseFingerprint>,
}

impl RecoveryEvidence {
    /// Whether this authorized evidence permits migrating `observed`.
    /// A bounded preflight (`digest: None`) may authorize an uncapped
    /// observation (`digest: Some(_)`) of the exact same files and marker;
    /// an already-digested authorization never accepts an undigested one.
    pub(super) fn authorizes(&self, observed: &Self) -> bool {
        self.live == observed.live
            && self.marker == observed.marker
            && self.path == observed.path
            && self.backup == observed.backup
            && match (&self.digest, &observed.digest) {
                (Some(a), Some(b)) => a == b,
                (None, Some(_)) | (None, None) => true,
                (Some(_), None) => false,
            }
    }

    fn verify(
        path: &Path,
        live: &Connection,
        marker: &crate::quarantine::MigrationQuarantine,
        pending: &[MigrationId],
        budget: preflight::WalkBudget,
    ) -> Result<Self, MigrationError> {
        let name = marker.backup().as_str();
        if pending.is_empty()
            || marker.pending() != pending
            || crate::epoch::validate_read_only(live)?
                != Some(crate::epoch::EpochOutcome::AlreadyRust)
            || Path::new(name).file_name() != Some(std::ffi::OsStr::new(name))
        {
            return Err(MigrationError::AuthorizedPlanStale);
        }
        let backup_path = path.with_file_name(name);
        let live_handle = authority::database_file_handle(path)?;
        let backup = authority::recovery_file(&backup_path)?;
        if backup == live_handle {
            return Err(MigrationError::PathIdentityChanged);
        }
        Self::require_standalone(&backup_path)?;
        let digest = if matches!(budget, preflight::WalkBudget::Uncapped) {
            Some(backup.fingerprint()?)
        } else {
            None
        };
        let evidence = Self {
            live: live_handle,
            marker: marker.clone(),
            path: backup_path,
            backup,
            digest,
        };
        evidence.verify_backup_snapshot(pending, budget)?;
        authority::validate_bound_path(path, &evidence.live)?;
        if !evidence.backup.regular_at(&evidence.path)? {
            return Err(MigrationError::AuthorizedPlanStale);
        }
        Self::require_standalone(&evidence.path)?;
        Ok(evidence)
    }

    fn verify_backup_snapshot(
        &self,
        pending: &[MigrationId],
        budget: preflight::WalkBudget,
    ) -> Result<(), MigrationError> {
        // Integrity and journal history must describe one SQLite snapshot
        // opened through the retained regular file, including legacy backups.
        let mut conn = self
            .backup
            .open_sqlite(&self.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        match budget {
            preflight::WalkBudget::Skip => {}
            preflight::WalkBudget::Capped(ops) => {
                match preflight::walk_database(&mut conn, preflight::WalkBudget::Capped(ops)) {
                    preflight::WalkOutcome::Skipped
                    | preflight::WalkOutcome::Finished(
                        preflight::DatabaseWalk::Clean | preflight::DatabaseWalk::BudgetSpent,
                    ) => {}
                    preflight::WalkOutcome::Failed(_) => {
                        return Err(MigrationError::BackupIntegrity(
                            "bounded backup integrity walk failed".into(),
                        ));
                    }
                }
            }
            preflight::WalkBudget::Uncapped => {
                let ok: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
                if ok != "ok" {
                    return Err(MigrationError::BackupIntegrity(ok));
                }
            }
        }
        let tx = conn.transaction()?;
        let tables: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('event', 'event_sequence')",
            [],
            |row| row.get(0),
        )?;
        tx.prepare("SELECT id, aggregate_id, seq, created, type, data FROM event LIMIT 0")?;
        tx.prepare("SELECT aggregate_id, seq, owner_id FROM event_sequence LIMIT 0")?;
        let migrations = crate::migrations::ProductionMigrations::load()?;
        let owed = plan_read_only(&tx, migrations.as_slice().as_slice())?;
        // A marker is first committed *after* one migration. A copy of
        // the interrupted store owes exactly the same work and is invalid.
        if tables != 2 || owed.len() <= pending.len() || !owed.ends_with(pending) {
            return Err(MigrationError::AuthorizedPlanStale);
        }
        Ok(())
    }

    // The digest covers the main file. Do not accept a SQLite view that
    // depends on unverified pages in an adjacent log.
    fn require_standalone(path: &Path) -> Result<(), MigrationError> {
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            match std::fs::symlink_metadata(sidecar) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(meta) if meta.is_file() && (suffix == "-shm" || meta.len() == 0) => {}
                Ok(_) => return Err(MigrationError::AuthorizedPlanStale),
            }
        }
        Ok(())
    }

    fn revalidate_for_commit(&self, live: &Path) -> Result<(), MigrationError> {
        authority::validate_bound_path(live, &self.live)?;
        if !self.backup.regular_at(&self.path)? {
            return Err(MigrationError::AuthorizedPlanStale);
        }
        Self::require_standalone(&self.path)?;
        match &self.digest {
            Some(expected) => {
                if &self.backup.fingerprint()? != expected {
                    return Err(MigrationError::AuthorizedPlanStale);
                }
            }
            None => {
                let before = self.backup.fingerprint()?;
                self.verify_backup_snapshot(
                    self.marker.pending(),
                    preflight::WalkBudget::Uncapped,
                )?;
                if self.backup.fingerprint()? != before {
                    return Err(MigrationError::AuthorizedPlanStale);
                }
            }
        }
        if !self.backup.regular_at(&self.path)? {
            return Err(MigrationError::AuthorizedPlanStale);
        }
        Self::require_standalone(&self.path)
    }
}

/// Consistent snapshot via the SQLite backup API to a create-new destination.
fn take_backup(
    src: &Connection,
    db_path: &Path,
    backup_dir: &Path,
    clock: &dyn ClockAuthority,
) -> Result<BackupReceipt, MigrationError> {
    std::fs::create_dir_all(backup_dir)?;
    let file_name = db_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = format!(
        "{file_name}.pre-rust-migration.{}.{}",
        clock.now().as_millis(),
        std::process::id(),
    );
    let mut claimed = None;
    for suffix in 0_u32..=1024 {
        let candidate = if suffix == 0 {
            format!("{base}.bak")
        } else {
            format!("{base}-{suffix}.bak")
        };
        let candidate_path = backup_dir.join(&candidate);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // The backup holds everything the store holds; only its owner reads it.
        // Unix enforces 0600; Windows inherits the resolved parent directory's
        // ACL until shared Windows ACL extraction lands.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&candidate_path) {
            Ok(_file) => {
                claimed = Some((candidate, candidate_path));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let (unique, backup_path) = match claimed {
        Some(pair) => pair,
        None => {
            return Err(MigrationError::BackupDestinationExists(
                backup_dir.join(format!("{base}.bak")),
            ));
        }
    };
    let copied = (|| -> Result<(), MigrationError> {
        let mut dst = Connection::open(&backup_path)?;
        let backup = rusqlite::backup::Backup::new(src, &mut dst)?;
        backup.run_to_completion(64, std::time::Duration::from_millis(5), None)?;
        Ok(())
    })();
    if let Err(error) = copied {
        let _ = std::fs::remove_file(&backup_path);
        return Err(error);
    }
    let (bytes, fingerprint) = verify_backup(&backup_path)?;
    let id = BackupId::new(unique)
        .ok_or_else(|| MigrationError::BackupIntegrity("empty backup id".into()))?;
    Ok(BackupReceipt {
        id,
        source: db_path.to_owned(),
        backup: backup_path,
        bytes,
        fingerprint,
    })
}

/// Apply pending migrations to the database at `db_path`.
///
/// The journal timestamp comes from the named production clock adapter. Use
/// [`apply_with_clock`] to inject a deterministic one.
pub fn apply(
    db_path: &Path,
    backup_dir: &Path,
    engine_version: &str,
    migrations: &[&dyn Migration],
) -> Result<MigrationOutcome, MigrationError> {
    apply_with_clock(
        db_path,
        backup_dir,
        engine_version,
        migrations,
        &crate::clock::SystemClock,
    )
}

/// [`apply`] under an injected clock authority.
///
/// `rust_migration.time_completed` is a DURABLE row. It used to be written by
/// `strftime('%s','now') * 1000` inside the INSERT — an ambient clock read that
/// `clippy::disallowed_methods` cannot see, because that gate matches Rust call
/// paths and this one lived in SQL text. Row-11 law does not stop at the
/// language boundary, so both the journal timestamp and backup filename now
/// come from the injected [`grapt_types::ClockAuthority`].
pub fn apply_with_clock(
    db_path: &Path,
    backup_dir: &Path,
    engine_version: &str,
    migrations: &[&dyn Migration],
    clock: &dyn ClockAuthority,
) -> Result<MigrationOutcome, MigrationError> {
    apply_inner(
        db_path,
        backup_dir,
        engine_version,
        migrations,
        clock,
        Interrupt::None,
    )
}

/// cfg(test)-sealed crash-cut seam.
///
/// Every variant that injects behaviour is unnameable in production builds, so
/// no production caller can interrupt a migration run or inject a concurrent
/// mutator between backup and migration.
enum Interrupt {
    None,
    /// Runs a hook between the backup and the first migration transaction.
    #[cfg(test)]
    AfterBackup(Box<dyn FnOnce()>),
    /// Stops before the first migration transaction opens — the cut point
    /// AFTER the backup exists and BEFORE any marker.
    #[cfg(test)]
    BeforeFirstTransaction,
    /// Stops after `up` returned but before the journal row and marker settle,
    /// so the transaction rolls back.
    #[cfg(test)]
    BeforeCommitOf(usize),
    /// Stops after the given migration's transaction commits — the true
    /// between-migrations state.
    #[cfg(test)]
    AfterCommitOf(usize),
}

impl Interrupt {
    fn after_backup(self) -> Self {
        match self {
            #[cfg(test)]
            Interrupt::AfterBackup(hook) => {
                hook();
                Interrupt::None
            }
            other => other,
        }
    }

    #[cfg(test)]
    fn stops_before_commit_of(&self, position: usize) -> bool {
        matches!(self, Interrupt::BeforeCommitOf(cut) if *cut == position)
    }

    #[cfg(test)]
    fn stops_after_commit_of(&self, position: usize) -> bool {
        matches!(self, Interrupt::AfterCommitOf(cut) if *cut == position)
    }

    #[cfg(test)]
    fn stops_before_first_transaction(&self) -> bool {
        matches!(self, Interrupt::BeforeFirstTransaction)
    }
}

/// A stale snapshot's backup file must never survive as an apparent rollback
/// point: remove it
/// best-effort, then return ONLY the typed refusal.
fn refuse_stale(backup: &BackupReceipt) -> MigrationError {
    let _ = std::fs::remove_file(&backup.backup);
    MigrationError::SnapshotStale
}

fn data_version(conn: &Connection) -> Result<i64, MigrationError> {
    Ok(conn.query_row("PRAGMA data_version", [], |r| r.get(0))?)
}

/// `after_backup` is a test seam: it runs between the backup and the first
/// migration transaction, where a concurrent committer can invalidate the
/// snapshot (review round 2, item F). Production passes a no-op.
fn apply_inner(
    db_path: &Path,
    backup_dir: &Path,
    engine_version: &str,
    migrations: &[&dyn Migration],
    clock: &dyn ClockAuthority,
    interrupt: Interrupt,
) -> Result<MigrationOutcome, MigrationError> {
    apply_inner_with_authorization(
        db_path,
        backup_dir,
        engine_version,
        migrations,
        clock,
        authority::WritableTarget::Path,
        interrupt,
    )
}

pub(in crate::persistence) fn apply_bound_with_clock(
    db_path: &Path,
    backup_dir: &Path,
    engine_version: &str,
    migrations: &[&dyn Migration],
    clock: &dyn ClockAuthority,
    handle: &authority::DatabaseFileHandle,
) -> Result<MigrationOutcome, MigrationError> {
    apply_inner_with_authorization(
        db_path,
        backup_dir,
        engine_version,
        migrations,
        clock,
        authority::WritableTarget::Bound(handle),
        Interrupt::None,
    )
}

/// Compare the complete marker under the first Immediate lock, before
/// stamping the epoch or replacing the marker in the same transaction.
fn prepare_journal(
    tx: &rusqlite::Transaction<'_>,
    engine_version: &str,
    authorized: Option<authority::AuthorizedMigration<'_>>,
) -> Result<(), MigrationError> {
    let ts_era = crate::epoch::validate_read_only(tx)?.is_none();
    if let Some(authorized) = authorized {
        let expected = authorized.plan.recovery.as_deref();
        if crate::quarantine::inspect(tx)?.as_ref() != expected.map(|e| &e.marker)
            || (ts_era && expected.is_some())
        {
            return Err(MigrationError::AuthorizedPlanStale);
        }
    }
    if ts_era {
        crate::epoch::stamp_within(tx, engine_version)?;
    }
    tx.execute(
        "CREATE TABLE IF NOT EXISTS rust_migration (
                    id TEXT PRIMARY KEY,
                    time_completed INTEGER NOT NULL
                )",
        [],
    )?;
    // The marker table is created in the SAME transaction as the
    // journal, so a database can never carry a journal without the
    // place its interruption would be recorded.
    crate::quarantine::ensure_table(tx)?;
    Ok(())
}

fn apply_inner_with_authorization(
    db_path: &Path,
    backup_dir: &Path,
    engine_version: &str,
    migrations: &[&dyn Migration],
    clock: &dyn ClockAuthority,
    target: authority::WritableTarget<'_>,
    interrupt: Interrupt,
) -> Result<MigrationOutcome, MigrationError> {
    let authorized = target.authorization();
    let bound = target.handle();
    if let Some(authorized) = authorized {
        authority::validate_before_sqlite_open(db_path, authorized)?;
    }
    if let Some(handle) = bound {
        authority::validate_bound_path(db_path, handle)?;
    }
    let mut conn = match bound {
        Some(handle) => handle.open_sqlite(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?,
        None => Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?,
    };
    if let Some(handle) = bound {
        authority::validate_bound_path(db_path, handle)?;
    }

    // Phase 1: read-only. Every refusal path leaves the database untouched.
    // PRAGMA data_version is the staleness fence: it changes when ANY OTHER
    // connection commits, so the plan/backup/migrate sequence can prove no
    // foreign commit slipped between its phases.
    let fence = data_version(&conn)?;
    let pending = validate_and_plan(&conn, migrations)?;
    if let Some(authorized) = authorized {
        authority::validate_authorization(db_path, migrations, &pending, authorized)?;
    }
    if pending.is_empty() {
        return Ok(MigrationOutcome::AlreadyCurrent);
    }

    // Phase 2: verified consistent rollback point, before ANY mutation.
    let backup = take_backup(&conn, db_path, backup_dir, clock)?;
    if data_version(&conn)? != fence {
        return Err(refuse_stale(&backup));
    }
    #[cfg_attr(not(test), allow(unused_variables))]
    let interrupt = interrupt.after_backup();
    // CUT POINT: after a verified rollback point exists, before any marker.
    // The database is still byte-for-byte pre-migration here.
    #[cfg(test)]
    if interrupt.stops_before_first_transaction() {
        return Err(MigrationError::Interrupted("before-first-transaction"));
    }

    // Phase 3: first transaction atomically stamps (if oracle-era) + creates the
    // journal and the quarantine marker + applies/records migration #1.
    let mut applied = Vec::new();
    for (position, &index) in pending.iter().enumerate() {
        let migration = migrations[index];
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if position == 0 {
            // Re-fence and re-plan INSIDE the first Immediate transaction:
            // the backup must correspond to exactly the state being migrated.
            if data_version(&tx)? != fence {
                return Err(refuse_stale(&backup));
            }
            if validate_and_plan(&tx, migrations)? != pending {
                return Err(refuse_stale(&backup));
            }
            if let Some(authorized) = authorized {
                if let Err(error) =
                    authority::validate_authorization(db_path, migrations, &pending, authorized)
                {
                    let _ = std::fs::remove_file(&backup.backup);
                    return Err(error);
                }
            }
            prepare_journal(&tx, engine_version, authorized)?;
        }
        migration
            .up(&tx)
            .map_err(|message| MigrationError::Failed {
                id: migration.id(),
                message: Box::new(message),
            })?;

        // CUT POINT: `up` succeeded but nothing has settled. Dropping the
        // transaction rolls back the schema change, the journal row and the
        // marker together — the same durable outcome as an interruption
        // between the rebuild's own steps, which is why those two cut points
        // share one witness rather than claiming separate attribution.
        #[cfg(test)]
        if interrupt.stops_before_commit_of(position) {
            drop(tx);
            return Err(MigrationError::Interrupted("before-commit"));
        }

        tx.execute(
            "INSERT INTO rust_migration (id, time_completed) VALUES (?1, ?2)",
            rusqlite::params![migration.id().as_str(), clock.now().as_millis()],
        )?;
        // SETTLE THE RUN'S OUTSTANDING DEBT, in the SAME transaction as the
        // work that just landed. The marker records the remainder AFTER this
        // migration, so it always names what is genuinely still owed rather
        // than what the run set out to do — which is what a resumed run and a
        // refused open both need to be truthful about.
        //
        // Because the marker settles with the work, there is no instant in
        // which a schema change is durable while the database reads as clean,
        // and none in which the marker survives a rollback that landed nothing.
        // The LAST migration's remainder is empty, and that is the only thing
        // that clears it.
        let remaining: Vec<MigrationId> = pending[position + 1..]
            .iter()
            .map(|&i| migrations[i].id())
            .collect();
        if remaining.is_empty() {
            crate::quarantine::leave(&tx)?;
        } else {
            crate::quarantine::enter(&tx, &remaining, &backup.id, clock.now().as_millis())?;
        }
        if let Some(evidence) = authorized
            .filter(|_| position == 0)
            .and_then(|a| a.plan.recovery.as_deref())
        {
            evidence.revalidate_for_commit(db_path)?;
        }
        tx.commit()?;
        applied.push(migration.id());

        // CUT POINT: this migration is durable and the next is not. The marker
        // survives, so the next open refuses and names the remainder.
        #[cfg(test)]
        if interrupt.stops_after_commit_of(position) {
            return Err(MigrationError::Interrupted("after-commit"));
        }
    }
    Ok(MigrationOutcome::Applied { applied, backup })
}

pub mod preflight;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod readiness_tests {
    use super::authority::preflight_read_only;
    use super::preflight::{
        BackupPermissions, CreateBackupFile, MigrationPlan, Obstruction, StoreReadiness,
        Unreadable, WriteBackupFile,
    };
    use crate::{apply_migrations, EventLog, ProductionMigrations};
    use rusqlite::Connection;
    use std::path::{Path, PathBuf};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const TYPESCRIPT_ERA_SCHEMA: &str = "
    CREATE TABLE event_sequence (
        aggregate_id text PRIMARY KEY,
        seq integer NOT NULL,
        owner_id text
    );
    CREATE TABLE event (
        id text PRIMARY KEY,
        aggregate_id text NOT NULL,
        seq integer NOT NULL,
        created integer NOT NULL,
        type text NOT NULL,
        data text NOT NULL
    );
    CREATE TABLE session (
        id text PRIMARY KEY,
        project_id text NOT NULL,
        workspace_id text,
        parent_id text,
        directory text NOT NULL,
        title text NOT NULL,
        time_updated integer NOT NULL
    );
    ";

    fn fresh_root(label: &str) -> TestResult<PathBuf> {
        let root = std::env::temp_dir().join(label);
        if root.exists() {
            std::fs::remove_dir_all(&root)?;
        }
        std::fs::create_dir_all(&root)?;
        Ok(root)
    }

    fn legacy_database(root: &Path, label: &str) -> TestResult<(PathBuf, Vec<u8>)> {
        let path = root.join(format!("{label}.db"));
        let connection = Connection::open(&path)?;
        connection.execute_batch(TYPESCRIPT_ERA_SCHEMA)?;
        connection.execute_batch(
            "
            INSERT INTO event_sequence VALUES ('ses_alpha', 0, NULL);
            INSERT INTO event VALUES
                ('evt_alpha', 'ses_alpha', 0, 1, 'session.created.1', '{}');
            INSERT INTO session VALUES
                ('ses_alpha', 'project', NULL, NULL, 'E:/w', 'Session', 1);
            ",
        )?;
        drop(connection);
        let bytes = std::fs::read(&path)?;
        Ok((path, bytes))
    }

    fn assert_migration_needed(readiness: StoreReadiness) -> MigrationPlan {
        match readiness {
            StoreReadiness::MigrationNeeded(plan) => plan,
            other => panic!("expected migration-needed readiness, found {other:?}"),
        }
    }

    fn assert_corrupt(readiness: StoreReadiness) {
        assert!(
            matches!(
                readiness,
                StoreReadiness::QuarantinedOrCorrupt(Obstruction::Integrity(_))
            ),
            "expected corrupt readiness, found {readiness:?}"
        );
    }

    fn backup_count(root: &Path) -> TestResult<usize> {
        let mut count = 0;
        for entry in std::fs::read_dir(root)? {
            if entry?.file_name().to_string_lossy().ends_with(".bak") {
                count += 1;
            }
        }
        Ok(count)
    }

    #[test]
    fn migration_needed_names_the_plan_and_does_not_write() -> TestResult {
        let root = fresh_root("ia1-b-migration-needed")?;
        let (database, before) = legacy_database(&root, "migration")?;
        let plan = assert_migration_needed(preflight_read_only(&database));
        assert_eq!(
            plan.pending.len(),
            ProductionMigrations::load()?.as_slice().len()
        );
        assert_eq!(
            plan.backup.location,
            database.parent().unwrap_or(Path::new(""))
        );
        assert_eq!(plan.backup.minimum_free_bytes, u64::try_from(before.len())?);
        assert_eq!(
            plan.backup.permissions,
            BackupPermissions {
                create_file: CreateBackupFile::Authorized,
                write_file: WriteBackupFile::Authorized,
            }
        );
        assert_eq!(backup_count(&root)?, 0);
        assert_eq!(std::fs::read(&database)?, before);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_migrated_store_is_ready_without_further_writes() -> TestResult {
        let root = fresh_root("ia1-b-ready")?;
        let (database, _) = legacy_database(&root, "ready")?;
        assert_migration_needed(preflight_read_only(&database));
        let migrations = ProductionMigrations::load()?;
        let backup_dir = root.join("backups");
        apply_migrations(
            &database,
            &backup_dir,
            "ia1-b-test",
            migrations.as_slice().as_slice(),
        )?;
        let before = std::fs::read(&database)?;
        assert!(matches!(
            preflight_read_only(&database),
            StoreReadiness::Ready
        ));
        assert_eq!(std::fs::read(&database)?, before);
        let connection =
            Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        assert_eq!(version, 2);
        drop(connection);
        assert_eq!(backup_count(&backup_dir)?, 1);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn absent_and_unreadable_paths_never_create_or_repair() -> TestResult {
        let root = fresh_root("ia1-b-refusals")?;
        let absent = root.join("absent.db");
        assert!(matches!(
            preflight_read_only(&absent),
            StoreReadiness::Absent
        ));
        assert!(!absent.exists());
        let directory = root.join("directory.db");
        std::fs::create_dir(&directory)?;
        assert!(matches!(
            preflight_read_only(&directory),
            StoreReadiness::Unreadable(Unreadable::NotAFile)
        ));
        let direct_absent = root.join("direct-absent.db");
        assert!(EventLog::open_read_only(&direct_absent).is_err());
        assert!(!direct_absent.exists());
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn corrupt_bytes_and_foreign_epochs_are_typed_without_writes() -> TestResult {
        let root = fresh_root("ia1-b-corrupt")?;
        let text = root.join("text.db");
        std::fs::write(&text, b"definitely not SQLite")?;
        let before = std::fs::read(&text)?;
        assert_corrupt(preflight_read_only(&text));
        assert_eq!(std::fs::read(&text)?, before);
        let (foreign, _) = legacy_database(&root, "foreign")?;
        Connection::open(&foreign)?.execute_batch("PRAGMA user_version = 99")?;
        let before = std::fs::read(&foreign)?;
        match preflight_read_only(&foreign) {
            StoreReadiness::QuarantinedOrCorrupt(Obstruction::Epoch(_)) => {}
            other => panic!("expected a foreign epoch, found {other:?}"),
        }
        assert_eq!(std::fs::read(&foreign)?, before);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_bounded_integrity_failure_is_never_ready() -> TestResult {
        let root = fresh_root("ia1-b-quick-check")?;
        let (database, _) = legacy_database(&root, "quick-check")?;
        {
            let connection = Connection::open(&database)?;
            connection.execute("CREATE TABLE readiness_probe (value text NOT NULL)", [])?;
            connection.execute(
                "INSERT INTO readiness_probe VALUES (?1)",
                ["x".repeat(1_000)],
            )?;
        }
        let mut bytes = std::fs::read(&database)?;
        const ISOLATED_PAGE: usize = 4 * 4_096;
        assert!(bytes.len() > ISOLATED_PAGE);
        bytes[ISOLATED_PAGE] ^= 0xff;
        std::fs::write(&database, &bytes)?;
        let before = std::fs::read(&database)?;
        assert_corrupt(preflight_read_only(&database));
        assert_eq!(std::fs::read(&database)?, before);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// A real run of the production set, stopped after its first migration
    /// committed: the marker names the rest and the backup sits beside it.
    fn interrupted(root: &Path, label: &str) -> TestResult<PathBuf> {
        let (database, _) = legacy_database(root, label)?;
        let migrations = ProductionMigrations::load()?;
        let stopped = super::apply_inner(
            &database,
            root,
            "resume-test",
            migrations.as_slice().as_slice(),
            &crate::clock::SystemClock,
            super::Interrupt::AfterCommitOf(0),
        );
        assert!(
            matches!(
                stopped,
                Err(super::MigrationError::Interrupted("after-commit"))
            ),
            "the run must stop between migrations: {stopped:?}"
        );
        Ok(database)
    }

    fn marker_backup(database: &Path) -> TestResult<PathBuf> {
        let quarantine = crate::quarantine::inspect(&Connection::open(database)?)?
            .ok_or("the interrupted run left no marker")?;
        let parent = database.parent().ok_or("database has no parent")?;
        Ok(parent.join(quarantine.backup().as_str()))
    }

    fn assert_quarantined(readiness: StoreReadiness) {
        assert!(
            matches!(
                readiness,
                StoreReadiness::QuarantinedOrCorrupt(Obstruction::Quarantine(_))
            ),
            "expected the marker's refusal, found {readiness:?}"
        );
    }

    #[test]
    fn a_verified_interrupted_migration_resumes_under_the_owned_open() -> TestResult {
        let root = fresh_root("rel-resume-verified")?;
        let database = interrupted(&root, "resume")?;
        let plan = assert_migration_needed(preflight_read_only(&database));
        let migrations = ProductionMigrations::load()?;
        assert_eq!(plan.pending.len() + 1, migrations.as_slice().len());
        let opened = crate::EventStore::open_owned(
            &database,
            "resume-test",
            crate::OwnedOpenAuthority::Migrate(plan),
        )?;
        assert!(matches!(
            opened.receipt(),
            crate::OwnedOpenReceipt::Migrated { .. }
        ));
        drop(opened);
        assert!(matches!(
            preflight_read_only(&database),
            StoreReadiness::Ready
        ));
        assert!(crate::quarantine::inspect(&Connection::open(&database)?)?.is_none());
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn an_interrupted_migration_without_its_verified_backup_stays_refused() -> TestResult {
        let root = fresh_root("rel-resume-unverified")?;
        let missing = interrupted(&root, "missing")?;
        std::fs::remove_file(marker_backup(&missing)?)?;
        let before = std::fs::read(&missing)?;
        assert_quarantined(preflight_read_only(&missing));
        assert_eq!(std::fs::read(&missing)?, before);

        let damaged = interrupted(&root, "damaged")?;
        std::fs::write(marker_backup(&damaged)?, b"not a rollback point")?;
        assert_quarantined(preflight_read_only(&damaged));

        let elsewhere = interrupted(&root, "elsewhere")?;
        let named = marker_backup(&elsewhere)?;
        let outside = root.join("outside");
        std::fs::create_dir(&outside)?;
        let file = named.file_name().ok_or("backup has no name")?;
        std::fs::rename(&named, outside.join(file))?;
        Connection::open(&elsewhere)?.execute(
            "UPDATE rust_migration_run SET backup = ?1",
            [format!("outside/{}", file.to_string_lossy())],
        )?;
        assert_quarantined(preflight_read_only(&elsewhere));
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn recovery_requires_a_distinct_earlier_store_and_a_rust_owned_live_file() -> TestResult {
        let root = tempfile::tempdir()?;
        for case in ["self", "alias", "empty", "copy", "legacy-live"] {
            let db = interrupted(root.path(), case)?;
            let backup = marker_backup(&db)?;
            match case {
                "self" => {
                    Connection::open(&db)?
                        .execute("UPDATE rust_migration_run SET backup='self.db'", [])?;
                }
                "alias" => {
                    std::fs::remove_file(&backup)?;
                    std::fs::hard_link(&db, &backup)?;
                }
                "empty" => {
                    std::fs::remove_file(&backup)?;
                    Connection::open(&backup)?.execute_batch("VACUUM")?;
                }
                "copy" => {
                    std::fs::copy(&db, &backup)?;
                }
                "legacy-live" => Connection::open(&db)?.execute_batch("PRAGMA user_version=0")?,
                _ => panic!("unknown case"),
            }
            assert_quarantined(preflight_read_only(&db));
        }
        Ok(())
    }

    #[test]
    fn recovery_rechecks_the_marker_and_rollback_file_inside_the_first_transaction() -> TestResult {
        let root = tempfile::tempdir()?;
        for case in ["marker", "content", "identity", "wal"] {
            let db = interrupted(root.path(), case)?;
            let backup = marker_backup(&db)?;
            let plan = assert_migration_needed(preflight_read_only(&db));
            let handle = super::authority::database_file_handle(&db)?;
            let migrations = ProductionMigrations::load()?;
            if case == "marker" {
                Connection::open(&db)?
                    .execute("UPDATE rust_migration_run SET started_ms=started_ms+1", [])?;
            }
            let hook = move || match case {
                "wal" => {
                    assert!(std::fs::write(backup.with_extension("bak-wal"), b"foreign").is_ok())
                }
                "content" => assert!(std::fs::write(backup, b"damaged").is_ok()),
                "identity" => {
                    let held = backup.with_extension("held");
                    if let Err(error) = std::fs::rename(&backup, &held) {
                        // The retained Windows handle denies delete sharing.
                        assert!(
                            cfg!(windows)
                                && (error.kind() == std::io::ErrorKind::PermissionDenied
                                    || error.raw_os_error() == Some(32))
                        );
                        assert!(std::fs::write(backup, b"damaged").is_ok());
                    } else {
                        assert!(std::fs::copy(held, backup).is_ok());
                    }
                }
                _ => {}
            };
            let result = super::apply_inner_with_authorization(
                &db,
                root.path(),
                "resume",
                migrations.as_slice().as_slice(),
                &crate::clock::SystemClock,
                super::authority::WritableTarget::Authorized(
                    super::authority::AuthorizedMigration {
                        plan: &plan,
                        handle: &handle,
                    },
                ),
                super::Interrupt::AfterBackup(Box::new(hook)),
            );
            assert!(
                matches!(result, Err(super::MigrationError::AuthorizedPlanStale)),
                "{case}: {result:?}"
            );
            let conn = Connection::open(&db)?;
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM rust_migration", [], |r| r
                    .get::<_, i64>(0))?,
                1
            );
            assert!(crate::quarantine::inspect(&conn)?.is_some());
        }
        Ok(())
    }

    #[test]
    fn an_interrupted_migration_whose_marker_disagrees_with_its_journal_stays_refused() -> TestResult
    {
        let root = fresh_root("rel-resume-disagree")?;
        let database = interrupted(&root, "disagree")?;
        let migrations = ProductionMigrations::load()?;
        let last = migrations
            .as_slice()
            .as_slice()
            .last()
            .map(|migration| migration.id())
            .ok_or("the production set is empty")?;
        Connection::open(&database)?.execute(
            "UPDATE rust_migration_run SET pending = ?1",
            [last.as_str()],
        )?;
        assert_quarantined(preflight_read_only(&database));
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_quarantine_marker_refuses_before_migration_planning() -> TestResult {
        let root = fresh_root("ia1-b-quarantine")?;
        let (database, _) = legacy_database(&root, "quarantine")?;
        let migrations = ProductionMigrations::load()?;
        apply_migrations(
            &database,
            &root.join("backups"),
            "ia1-b-test",
            migrations.as_slice().as_slice(),
        )?;
        Connection::open(&database)?.execute_batch(
            "
            INSERT OR REPLACE INTO rust_migration_run
                (id, started_ms, pending, backup)
            VALUES (1, 1, '20260811_rebuild_event_tables_family_tagged', 'test-backup');
            ",
        )?;
        let before = std::fs::read(&database)?;
        match preflight_read_only(&database) {
            StoreReadiness::QuarantinedOrCorrupt(Obstruction::Quarantine(quarantine)) => {
                assert_eq!(quarantine.pending().len(), 1);
                assert_eq!(quarantine.backup().as_str(), "test-backup");
            }
            other => panic!("expected migration quarantine, found {other:?}"),
        }
        assert_eq!(std::fs::read(&database)?, before);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn fixed_clock_successive_migrations_disambiguate_backup_filenames() -> TestResult {
        use super::{apply_with_clock, ClockAuthority, Migration, MigrationOutcome};
        #[derive(Debug)]
        struct FixedClock(i64);
        impl ClockAuthority for FixedClock {
            fn now(&self) -> grapt_types::Timestamp {
                grapt_types::Timestamp::from_millis(self.0)
            }
        }
        struct Step(&'static str, &'static str);
        impl Migration for Step {
            fn id(&self) -> grapt_types::MigrationId {
                grapt_types::MigrationId::new(self.0)
                    .unwrap_or_else(|| panic!("invalid migration id: {}", self.0))
            }
            fn up(&self, tx: &rusqlite::Transaction<'_>) -> Result<(), crate::MigrationStepError> {
                tx.execute_batch(self.1)
                    .map_err(crate::MigrationStepError::from)
            }
        }

        let root = fresh_root("fixed-clock-backup-suffix")?;
        let (database, _) = legacy_database(&root, "two-steps")?;
        let backups = root.join("backups");
        let clock = FixedClock(1_700_000_000_000);
        let first = Step("20260801_first_step", "CREATE TABLE t_first (id INTEGER);");
        let second = Step(
            "20260802_second_step",
            "CREATE TABLE t_second (id INTEGER);",
        );

        let outcome_one = apply_with_clock(&database, &backups, "test-1", &[&first], &clock)?;
        let backup_one = match outcome_one {
            MigrationOutcome::Applied { backup, .. } => backup.backup,
            other => panic!("expected first migration applied, got {other:?}"),
        };
        let outcome_two =
            apply_with_clock(&database, &backups, "test-2", &[&first, &second], &clock)?;
        let backup_two = match outcome_two {
            MigrationOutcome::Applied { backup, .. } => backup.backup,
            other => panic!("expected second migration applied, got {other:?}"),
        };
        assert_ne!(backup_one, backup_two);
        assert!(backup_one.is_file() && backup_two.is_file());
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn concurrent_fixed_clock_backups_claim_distinct_intact_files() -> TestResult {
        use super::{apply_with_clock, ClockAuthority, Migration, MigrationOutcome};
        use std::collections::BTreeSet;
        use std::sync::{Arc, Barrier};

        #[derive(Debug)]
        struct FixedClock(i64);
        impl ClockAuthority for FixedClock {
            fn now(&self) -> grapt_types::Timestamp {
                grapt_types::Timestamp::from_millis(self.0)
            }
        }
        struct NoopStep;
        impl Migration for NoopStep {
            fn id(&self) -> grapt_types::MigrationId {
                grapt_types::MigrationId::new("20260801_concurrent_step")
                    .unwrap_or_else(|| panic!("invalid migration id"))
            }
            fn up(&self, tx: &rusqlite::Transaction<'_>) -> Result<(), crate::MigrationStepError> {
                tx.execute_batch("CREATE TABLE t_concurrent (id INTEGER);")
                    .map_err(crate::MigrationStepError::from)
            }
        }

        let root = fresh_root("concurrent-fixed-clock-backups")?;
        let backups = Arc::new(root.join("backups"));
        let threads = 8_usize;
        let mut dbs = Vec::with_capacity(threads);
        for index in 0..threads {
            let dir = root.join(format!("db-{index}"));
            std::fs::create_dir_all(&dir)?;
            let (db_path, _) = legacy_database(&dir, "shared-name")?;
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(&format!(
                "CREATE TABLE marker (val INTEGER); INSERT INTO marker (val) VALUES ({index});"
            ))?;
            dbs.push((index as i64, db_path));
        }

        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for (marker, db_path) in dbs {
            let barrier = Arc::clone(&barrier);
            let backups = Arc::clone(&backups);
            handles.push(std::thread::spawn(
                move || -> Result<(i64, PathBuf), Box<dyn std::error::Error + Send + Sync>> {
                    let clock = FixedClock(1_700_000_000_000);
                    let step = NoopStep;
                    barrier.wait();
                    let outcome =
                        apply_with_clock(&db_path, &backups, "concurrent", &[&step], &clock)
                            .map_err(|error| error.to_string())?;
                    match outcome {
                        MigrationOutcome::Applied { backup, .. } => Ok((marker, backup.backup)),
                        other => Err(format!("expected Applied, got {other:?}").into()),
                    }
                },
            ));
        }

        let mut seen_paths = BTreeSet::new();
        for handle in handles {
            let (expected_marker, backup_path) = handle
                .join()
                .map_err(|_| "backup thread panicked".to_owned())?
                .map_err(|error| -> Box<dyn std::error::Error> { error })?;
            assert!(
                seen_paths.insert(backup_path.clone()),
                "duplicate backup path claimed: {}",
                backup_path.display()
            );
            let conn = Connection::open(&backup_path)?;
            let actual: i64 = conn.query_row("SELECT val FROM marker", [], |row| row.get(0))?;
            assert_eq!(actual, expected_marker);
        }
        assert_eq!(seen_paths.len(), threads);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn bounded_recovery_authorization_keeps_strict_equality() -> TestResult {
        let root = fresh_root("rel-bounded-auth-eq")?;
        let database = interrupted(&root, "eq")?;
        let bounded = assert_migration_needed(
            super::authority::preflight_bounded_observed(&database).readiness,
        );
        let uncapped = assert_migration_needed(preflight_read_only(&database));
        assert_ne!(bounded, uncapped);
        assert!(bounded.authorizes(&uncapped));
        assert!(!uncapped.authorizes(&bounded));

        let backup = marker_backup(&database)?;
        Connection::open(&backup)?.execute_batch("CREATE TABLE harmless_note (id INTEGER);")?;
        let mutated = assert_migration_needed(preflight_read_only(&database));
        assert_ne!(uncapped, mutated);
        assert!(!uncapped.authorizes(&mutated));
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }
}
