mod verify;

pub(crate) use verify::compare_migrated_domain;

use crate::export::{export_domain, DomainExport, DomainExportError};
use crate::journal::{self, CheckpointEvidence, Journal, JournalError, RehearsalPhase};
use crate::snapshot::{
    fingerprint_file, open_read_only, revalidate_distinct_physical_files, PhysicalFileIdentity,
    SnapshotError,
};
use grapt_store::BoundDatabaseFile;
use grapt_types::{ClockAuthority, DatabaseFingerprint, MigrationId};
use std::path::{Path, PathBuf};
#[cfg(test)]
use verify::allowed_empty_plugin_state_creation;
use verify::{
    compare_domain, ensure_snapshot, migrate_or_reconcile, normalized_destination,
    read_applied_migrations, rebuild_permission_projections, require_distinct_present,
    validate_invocation_paths,
};

const CLONE_FILE: &str = "migration-candidate.sqlite3";
const BACKUP_FILE: &str = "pre-mutation-rollback.sqlite3";
const ROLLBACK_FILE: &str = "rollback-restored.sqlite3";

#[derive(Debug, thiserror::Error)]
pub enum RehearsalError {
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error(transparent)]
    Export(#[from] DomainExportError),
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error("store migration: {0}")]
    Migration(#[from] grapt_store::MigrationError),
    #[error("store open for projection rebuild: {0}")]
    Store(#[from] grapt_store::WriteError),
    #[error("bound writable database: {0}")]
    BoundDatabase(#[from] grapt_store::BoundDatabaseError),
    #[error("permission projection rebuild: {0}")]
    Permission(#[from] grapt_permission::PermissionHttpError),
    #[error("permission replay source: {0}")]
    PermissionReplaySource(String),
    #[error("rehearsal sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{stage} domain comparison failed: expected {expected}, observed {observed}")]
    DomainMismatch {
        stage: &'static str,
        expected: String,
        observed: String,
    },
    #[error("existing checkpoint paths do not match this rehearsal invocation")]
    PathMismatch,
    #[error("the read-only source aliases a migration artifact path: {0:?}")]
    SourceArtifactAlias(PathBuf),
    #[error("standalone rollback source, backup, and destination must be distinct paths")]
    RestorePathAlias,
    #[error("source database changed after its read-only audit")]
    SourceChanged,
    #[error("migration candidate changed after its durable migrated checkpoint")]
    CandidateChanged,
    #[error("migration candidate readiness refuses rehearsal: {0}")]
    Readiness(String),
    #[error("migration journal records more than {maximum} migrations")]
    TooManyMigrations { maximum: usize },
    #[error("the store created more than {maximum} bounded internal backup attempts")]
    TooManyInternalBackups { maximum: usize },
    #[error("migration completed without reaching Ready classification: {0}")]
    NotReadyAfterMigration(String),
}

#[derive(Debug, Clone)]
pub struct RollbackReceipt {
    path: PathBuf,
    file_fingerprint: DatabaseFingerprint,
    domain_fingerprint: DatabaseFingerprint,
}

impl RollbackReceipt {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn file_fingerprint(&self) -> &DatabaseFingerprint {
        &self.file_fingerprint
    }

    pub fn domain_fingerprint(&self) -> &DatabaseFingerprint {
        &self.domain_fingerprint
    }
}

#[derive(Debug, Clone)]
pub struct RehearsalReceipt {
    pub(crate) root: PathBuf,
    pub(crate) run_id: MigrationId,
    source: PathBuf,
    candidate: PathBuf,
    source_file_fingerprint: DatabaseFingerprint,
    source_domain_fingerprint: DatabaseFingerprint,
    candidate_file_fingerprint: DatabaseFingerprint,
    /// The migrated candidate's canonical domain state.
    ///
    /// Recorded because it is the only ACTIVATION BASELINE that exists. Once a
    /// transition activates this candidate the engine begins writing to it, and
    /// the sole way to tell later whether any work happened after activation is
    /// to compare the domain then against the domain proven here. Without it a
    /// rollback could only guess, and guessing would let "restoring the backup
    /// is lossless" be said over discarded work.
    ///
    /// It is measured in the same read that produced `candidate_file_fingerprint`
    /// and the comparison against the source, so it costs no extra open.
    candidate_domain_fingerprint: DatabaseFingerprint,
    rollback: RollbackReceipt,
    applied_migrations: Vec<MigrationId>,
}

impl RehearsalReceipt {
    pub fn run_id(&self) -> &MigrationId {
        &self.run_id
    }

    pub fn source(&self) -> &Path {
        &self.source
    }

    pub fn candidate(&self) -> &Path {
        &self.candidate
    }

    pub fn source_file_fingerprint(&self) -> &DatabaseFingerprint {
        &self.source_file_fingerprint
    }

    pub fn source_domain_fingerprint(&self) -> &DatabaseFingerprint {
        &self.source_domain_fingerprint
    }

    /// The migrated candidate's domain state at the moment it was proven — the
    /// baseline a later rollback compares against to find work done after
    /// activation.
    pub fn candidate_domain_fingerprint(&self) -> &DatabaseFingerprint {
        &self.candidate_domain_fingerprint
    }

    pub fn candidate_file_fingerprint(&self) -> &DatabaseFingerprint {
        &self.candidate_file_fingerprint
    }

    pub fn rollback(&self) -> &RollbackReceipt {
        &self.rollback
    }

    pub fn applied_migrations(&self) -> &[MigrationId] {
        &self.applied_migrations
    }
}

pub fn inspect_status(root: &Path) -> Result<journal::RehearsalStatus, JournalError> {
    journal::inspect(root)
}

/// The canonical domain fingerprint of a database, read WITHOUT writing to it.
///
/// Exposed because a recovery disposition has to ask what the served database
/// looks like *now*, and the operator that asks must not have to open it
/// writably to find out — observing a database in order to decide whether to
/// roll it back must not itself be a first write contact that stamps ownership.
pub fn domain_fingerprint(database: &Path) -> Result<DatabaseFingerprint, RehearsalError> {
    let connection = open_read_only(database)?;
    let export = export_domain(&connection)?;
    drop(connection);
    Ok(export.fingerprint()?)
}

/// Restore a verified rollback database beside an interrupted or partially
/// migrated disposable candidate. The candidate is never overwritten: the
/// restored database is a new recovery artifact, so an operator can inspect
/// both truths before selecting either service.
pub fn restore_backup_rehearsal(
    source: &Path,
    backup: &Path,
    destination: &Path,
) -> Result<RollbackReceipt, RehearsalError> {
    let source = std::fs::canonicalize(source).map_err(SnapshotError::from)?;
    let backup = std::fs::canonicalize(backup).map_err(SnapshotError::from)?;
    let destination = normalized_destination(destination)?;
    if source == backup || source == destination || backup == destination {
        return Err(RehearsalError::RestorePathAlias);
    }
    let source_identity = PhysicalFileIdentity::required(&source)?;
    let backup_identity = PhysicalFileIdentity::required(&backup)?;
    let destination_identity = PhysicalFileIdentity::optional(&destination)?;
    require_distinct_present(&[
        Some(&source_identity),
        Some(&backup_identity),
        destination_identity.as_ref(),
    ])?;
    let source_connection = open_read_only(&source)?;
    let source_export = export_domain(&source_connection)?;
    drop(source_connection);
    let (backup_file_fingerprint, backup_export, restored_identity) = ensure_snapshot(
        &backup,
        &destination,
        &source_export,
        "standalone rollback restore",
        true,
        true,
    )?;
    revalidate_distinct_physical_files(&[&source_identity, &backup_identity, &restored_identity])?;
    compare_domain("standalone rollback", &source_export, &backup_export)?;
    Ok(RollbackReceipt {
        path: destination,
        file_fingerprint: backup_file_fingerprint,
        domain_fingerprint: backup_export.fingerprint()?,
    })
}

pub fn rehearse(
    source: &Path,
    root: &Path,
    run_id: MigrationId,
    engine_version: &str,
    clock: &dyn ClockAuthority,
) -> Result<RehearsalReceipt, RehearsalError> {
    rehearse_with_write_hook(source, root, run_id, engine_version, clock, || Ok(()))
}

fn rehearse_with_write_hook(
    source: &Path,
    root: &Path,
    run_id: MigrationId,
    engine_version: &str,
    clock: &dyn ClockAuthority,
    mut before_candidate_write: impl FnMut() -> Result<(), RehearsalError>,
) -> Result<RehearsalReceipt, RehearsalError> {
    std::fs::create_dir_all(root).map_err(SnapshotError::from)?;
    let root = std::fs::canonicalize(root).map_err(SnapshotError::from)?;
    let source = std::fs::canonicalize(source).map_err(SnapshotError::from)?;
    let clone_path = root.join(CLONE_FILE);
    let backup_path = root.join(BACKUP_FILE);
    let rollback_path = root.join(ROLLBACK_FILE);
    for artifact in [&clone_path, &backup_path, &rollback_path] {
        if source == *artifact {
            return Err(RehearsalError::SourceArtifactAlias(artifact.clone()));
        }
    }
    let source_identity = PhysicalFileIdentity::required(&source)?;
    let existing_clone_identity = PhysicalFileIdentity::optional(&clone_path)?;
    let existing_backup_identity = PhysicalFileIdentity::optional(&backup_path)?;
    let existing_rollback_identity = PhysicalFileIdentity::optional(&rollback_path)?;
    require_distinct_present(&[
        Some(&source_identity),
        existing_clone_identity.as_ref(),
        existing_backup_identity.as_ref(),
        existing_rollback_identity.as_ref(),
    ])?;
    let mut journal = Journal::open(&root, run_id.clone())?;

    let (_, source_file_fingerprint) = fingerprint_file(&source)?;
    let source_connection = open_read_only(&source)?;
    let source_export = export_domain(&source_connection)?;
    drop(source_connection);
    let source_domain_fingerprint = source_export.fingerprint()?;

    let mut evidence = journal
        .last_evidence()
        .cloned()
        .unwrap_or_else(|| CheckpointEvidence {
            source_path: source.clone(),
            clone_path: clone_path.clone(),
            backup_path: backup_path.clone(),
            rollback_path: rollback_path.clone(),
            source_file_fingerprint: source_file_fingerprint.as_str().to_owned(),
            source_domain_digest: source_domain_fingerprint.as_str().to_owned(),
            ..CheckpointEvidence::default()
        });
    validate_invocation_paths(
        &evidence,
        &source,
        &clone_path,
        &backup_path,
        &rollback_path,
    )?;
    if evidence.source_file_fingerprint != source_file_fingerprint.as_str()
        || evidence.source_domain_digest != source_domain_fingerprint.as_str()
    {
        return Err(RehearsalError::SourceChanged);
    }
    let resumed_after_source_audit = journal.has(RehearsalPhase::SourceAudited);
    if !resumed_after_source_audit {
        evidence.source_file_fingerprint = source_file_fingerprint.as_str().to_owned();
        evidence.source_domain_digest = source_domain_fingerprint.as_str().to_owned();
        journal.record(RehearsalPhase::SourceAudited, evidence.clone(), clock)?;
    }

    let mut rehearsal = Rehearsal {
        root,
        source,
        clone_path,
        backup_path,
        rollback_path,
        source_identity,
        source_file_fingerprint,
        source_export,
        journal,
        evidence,
        clock,
    };
    let copies = rehearsal.prepare_copies(resumed_after_source_audit)?;
    let candidate =
        rehearsal.migrate_candidate(&copies, engine_version, &mut before_candidate_write)?;
    let (rollback_file_fingerprint, rollback_export) = rehearsal.restore_rollback(&copies)?;

    Ok(RehearsalReceipt {
        root: rehearsal.root,
        run_id,
        source: rehearsal.source,
        candidate: rehearsal.clone_path,
        source_file_fingerprint: rehearsal.source_file_fingerprint,
        source_domain_fingerprint,
        candidate_file_fingerprint: candidate.file_fingerprint,
        candidate_domain_fingerprint: candidate.export.fingerprint()?,
        rollback: RollbackReceipt {
            path: rehearsal.rollback_path,
            file_fingerprint: rollback_file_fingerprint,
            domain_fingerprint: rollback_export.fingerprint()?,
        },
        applied_migrations: candidate.applied_migrations,
    })
}

struct Rehearsal<'a> {
    root: PathBuf,
    source: PathBuf,
    clone_path: PathBuf,
    backup_path: PathBuf,
    rollback_path: PathBuf,
    source_identity: PhysicalFileIdentity,
    source_file_fingerprint: DatabaseFingerprint,
    source_export: DomainExport,
    journal: Journal,
    evidence: CheckpointEvidence,
    clock: &'a dyn ClockAuthority,
}

struct PreparedCopies {
    clone_identity: PhysicalFileIdentity,
    backup_identity: PhysicalFileIdentity,
}

struct CandidateObservation {
    file_fingerprint: DatabaseFingerprint,
    export: DomainExport,
    applied_migrations: Vec<MigrationId>,
}

impl Rehearsal<'_> {
    fn prepare_copies(
        &mut self,
        resumed_after_source_audit: bool,
    ) -> Result<PreparedCopies, RehearsalError> {
        let clone_snapshot = ensure_snapshot(
            &self.source,
            &self.clone_path,
            &self.source_export,
            "initial disposable clone",
            !self.journal.has(RehearsalPhase::CloneCreated),
            !resumed_after_source_audit || !self.clone_path.exists(),
        );
        let (clone_file_fingerprint, clone_export, clone_identity) = match clone_snapshot {
            Ok(snapshot) => snapshot,
            Err(RehearsalError::DomainMismatch { .. })
                if self.journal.has(RehearsalPhase::CloneCreated) =>
            {
                return Err(RehearsalError::CandidateChanged);
            }
            Err(error) => return Err(error),
        };
        if !self.journal.has(RehearsalPhase::CloneCreated) {
            self.evidence.clone_file_fingerprint = Some(clone_file_fingerprint.as_str().to_owned());
            self.evidence.clone_domain_digest = Some(clone_export.digest_hex.clone());
            self.journal.record(
                RehearsalPhase::CloneCreated,
                self.evidence.clone(),
                self.clock,
            )?;
        }

        let (backup_file_fingerprint, backup_export, backup_identity) = ensure_snapshot(
            &self.clone_path,
            &self.backup_path,
            &self.source_export,
            "pre-mutation rollback backup",
            !self.journal.has(RehearsalPhase::BackupVerified),
            true,
        )?;
        if let Some(recorded) = &self.evidence.backup_file_fingerprint {
            if recorded != backup_file_fingerprint.as_str() {
                return Err(RehearsalError::SourceChanged);
            }
        }
        if !self.journal.has(RehearsalPhase::BackupVerified) {
            self.evidence.backup_file_fingerprint =
                Some(backup_file_fingerprint.as_str().to_owned());
            self.evidence.backup_domain_digest = Some(backup_export.digest_hex.clone());
            self.journal.record(
                RehearsalPhase::BackupVerified,
                self.evidence.clone(),
                self.clock,
            )?;
        }

        Ok(PreparedCopies {
            clone_identity,
            backup_identity,
        })
    }

    fn migrate_candidate(
        &mut self,
        copies: &PreparedCopies,
        engine_version: &str,
        before_candidate_write: &mut impl FnMut() -> Result<(), RehearsalError>,
    ) -> Result<CandidateObservation, RehearsalError> {
        revalidate_distinct_physical_files(&[
            &self.source_identity,
            &copies.clone_identity,
            &copies.backup_identity,
        ])?;
        let candidate_authority = BoundDatabaseFile::from_file(
            &self.clone_path,
            copies.clone_identity.try_clone_file()?,
        )?;
        before_candidate_write()?;
        migrate_or_reconcile(
            &candidate_authority,
            &self.clone_path,
            &self.root,
            engine_version,
            self.clock,
        )?;
        if !self.journal.has(RehearsalPhase::Migrated) {
            revalidate_distinct_physical_files(&[
                &self.source_identity,
                &copies.clone_identity,
                &copies.backup_identity,
            ])?;
            before_candidate_write()?;
            rebuild_permission_projections(
                &candidate_authority,
                &self.clone_path,
                &self.backup_path,
                engine_version,
            )?;
        }
        let (_, observed_source_file_fingerprint) = fingerprint_file(&self.source)?;
        let observed_source_connection = open_read_only(&self.source)?;
        let observed_source_export = export_domain(&observed_source_connection)?;
        drop(observed_source_connection);
        if observed_source_file_fingerprint != self.source_file_fingerprint
            || observed_source_export != self.source_export
        {
            return Err(RehearsalError::SourceChanged);
        }
        let (_, candidate_file_fingerprint) = fingerprint_file(&self.clone_path)?;
        let candidate_connection = open_read_only(&self.clone_path)?;
        let candidate_export = export_domain(&candidate_connection)?;
        let applied_migrations = read_applied_migrations(&candidate_connection)?;
        drop(candidate_connection);
        if self.journal.has(RehearsalPhase::Migrated)
            && (self.evidence.clone_file_fingerprint.as_deref()
                != Some(candidate_file_fingerprint.as_str())
                || self.evidence.clone_domain_digest.as_deref()
                    != Some(candidate_export.digest_hex.as_str()))
        {
            return Err(RehearsalError::CandidateChanged);
        }
        if !self.journal.has(RehearsalPhase::Migrated) {
            self.evidence.clone_file_fingerprint =
                Some(candidate_file_fingerprint.as_str().to_owned());
            self.evidence.clone_domain_digest = Some(candidate_export.digest_hex.clone());
            self.evidence.applied_migrations = applied_migrations
                .iter()
                .map(|migration| migration.as_str().to_owned())
                .collect();
            self.journal
                .record(RehearsalPhase::Migrated, self.evidence.clone(), self.clock)?;
        }
        compare_migrated_domain(&self.source_export, &candidate_export)?;
        if !self.journal.has(RehearsalPhase::MigrationCompared) {
            self.journal.record(
                RehearsalPhase::MigrationCompared,
                self.evidence.clone(),
                self.clock,
            )?;
        }

        Ok(CandidateObservation {
            file_fingerprint: candidate_file_fingerprint,
            export: candidate_export,
            applied_migrations,
        })
    }

    fn restore_rollback(
        &mut self,
        copies: &PreparedCopies,
    ) -> Result<(DatabaseFingerprint, DomainExport), RehearsalError> {
        revalidate_distinct_physical_files(&[
            &self.source_identity,
            &copies.clone_identity,
            &copies.backup_identity,
        ])?;
        let (rollback_file_fingerprint, rollback_export, rollback_identity) = ensure_snapshot(
            &self.backup_path,
            &self.rollback_path,
            &self.source_export,
            "rollback restore",
            !self.journal.has(RehearsalPhase::RollbackRestored),
            true,
        )?;
        revalidate_distinct_physical_files(&[
            &self.source_identity,
            &copies.clone_identity,
            &copies.backup_identity,
            &rollback_identity,
        ])?;
        if let Some(recorded) = &self.evidence.rollback_file_fingerprint {
            if recorded != rollback_file_fingerprint.as_str() {
                return Err(RehearsalError::SourceChanged);
            }
        }
        if !self.journal.has(RehearsalPhase::RollbackRestored) {
            self.evidence.rollback_file_fingerprint =
                Some(rollback_file_fingerprint.as_str().to_owned());
            self.evidence.rollback_domain_digest = Some(rollback_export.digest_hex.clone());
            self.journal.record(
                RehearsalPhase::RollbackRestored,
                self.evidence.clone(),
                self.clock,
            )?;
        }
        compare_domain("rollback", &self.source_export, &rollback_export)?;
        if !self.journal.has(RehearsalPhase::RollbackCompared) {
            self.journal.record(
                RehearsalPhase::RollbackCompared,
                self.evidence.clone(),
                self.clock,
            )?;
        }
        if !self.journal.has(RehearsalPhase::ReadyForHandoff) {
            self.journal.record(
                RehearsalPhase::ReadyForHandoff,
                self.evidence.clone(),
                self.clock,
            )?;
        }

        Ok((rollback_file_fingerprint, rollback_export))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_types::Timestamp;

    #[derive(Debug)]
    struct FixedClock;

    impl ClockAuthority for FixedClock {
        fn now(&self) -> Timestamp {
            Timestamp::from_millis(1_788_000_000_123)
        }
    }

    fn assert_candidate_swap_refused_at_write_boundary(swap_at_call: usize) {
        let root = std::env::temp_dir().join(format!(
            "grapt-r6mr-write-boundary-{}-{swap_at_call}",
            std::process::id()
        ));
        if root.exists() {
            std::fs::remove_dir_all(&root).unwrap_or_else(|error| {
                panic!("cannot clear exact test root {}: {error}", root.display())
            });
        }
        std::fs::create_dir_all(&root).unwrap_or_else(|error| {
            panic!("cannot create exact test root {}: {error}", root.display())
        });
        let source = root.join("source.sqlite3");
        let run_root = root.join("run");
        let connection = rusqlite::Connection::open(&source)
            .unwrap_or_else(|error| panic!("cannot create test database: {error}"));
        connection
            .execute_batch(
                "CREATE TABLE event_sequence (aggregate_id TEXT PRIMARY KEY, seq INTEGER NOT NULL, owner_id TEXT);
                 CREATE TABLE event (id TEXT PRIMARY KEY, aggregate_id TEXT NOT NULL, seq INTEGER NOT NULL, created INTEGER NOT NULL, type TEXT NOT NULL, data TEXT NOT NULL);
                 INSERT INTO event_sequence VALUES ('ses_identity', 0, NULL);
                 INSERT INTO event VALUES ('evt_identity', 'ses_identity', 0, 1, 'session.created.1', '{}');",
            )
            .unwrap_or_else(|error| panic!("cannot seed test database: {error}"));
        drop(connection);
        let before = fingerprint_file(&source)
            .unwrap_or_else(|error| panic!("cannot fingerprint test source: {error}"));
        let candidate = run_root.join(CLONE_FILE);
        let hook_source = source.clone();
        let hook_candidate = candidate.clone();
        let mut write_calls = 0_usize;
        let outcome = rehearse_with_write_hook(
            &source,
            &run_root,
            MigrationId::new("r6mr-write-boundary")
                .unwrap_or_else(|| panic!("literal migration id was refused")),
            "0.1.0",
            &FixedClock,
            || {
                write_calls = write_calls.saturating_add(1);
                if write_calls == swap_at_call {
                    std::fs::remove_file(&hook_candidate).map_err(SnapshotError::from)?;
                    std::fs::hard_link(&hook_source, &hook_candidate)
                        .map_err(SnapshotError::from)?;
                }
                Ok(())
            },
        );
        assert_eq!(
            write_calls, swap_at_call,
            "write-boundary hook was not reached"
        );
        #[cfg(unix)]
        assert!(
            matches!(
                outcome,
                Err(RehearsalError::BoundDatabase(
                    grapt_store::BoundDatabaseError::PathIdentityChanged
                ))
            ),
            "post-check swap reached an unexpected outcome: {outcome:?}"
        );
        #[cfg(windows)]
        assert!(
            matches!(
            outcome,
            Err(RehearsalError::Snapshot(SnapshotError::Io(ref error)))
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(32)
            ),
            "Windows identity lease did not refuse replacement: {outcome:?}"
        );
        assert_eq!(
            fingerprint_file(&source)
                .unwrap_or_else(|error| panic!("cannot refingerprint test source: {error}")),
            before
        );
        std::fs::remove_dir_all(&root).unwrap_or_else(|error| {
            panic!("cannot remove exact test root {}: {error}", root.display())
        });
    }

    #[test]
    fn candidate_identity_is_revalidated_at_the_write_boundary() {
        assert_candidate_swap_refused_at_write_boundary(1);
    }

    #[test]
    fn candidate_identity_binds_projection_rebuild_write_boundary() {
        assert_candidate_swap_refused_at_write_boundary(2);
    }

    fn table(name: &str, rows: u64, digest: &str, absent: bool) -> crate::export::TableStateDigest {
        crate::export::TableStateDigest {
            table: name.to_owned(),
            rows,
            digest_hex: digest.to_owned(),
            absent,
        }
    }

    #[test]
    fn plugin_state_allowance_admits_only_new_empty_named_tables() {
        for name in ["credential", "plugin_credential_owner", "kv"] {
            assert!(
                allowed_empty_plugin_state_creation(
                    &table(name, 0, "absent", true),
                    &table(name, 0, "empty", false),
                ),
                "{name} new-empty creation was refused"
            );
            assert!(
                !allowed_empty_plugin_state_creation(
                    &table(name, 4, "populated", false),
                    &table(name, 0, "empty", false),
                ),
                "a populated {name} table could be replaced"
            );
            assert!(
                !allowed_empty_plugin_state_creation(
                    &table(name, 0, "absent", true),
                    &table(name, 1, "one", false),
                ),
                "{name} creation could smuggle rows"
            );
        }
        for name in ["project", "plugin_websearch_selection"] {
            assert!(
                !allowed_empty_plugin_state_creation(
                    &table(name, 0, "absent", true),
                    &table(name, 0, "empty", false),
                ),
                "{name} was admitted outside the ruled set"
            );
        }
    }
}
