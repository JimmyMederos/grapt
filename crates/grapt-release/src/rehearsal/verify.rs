//! Rehearsal snapshot verification, domain comparison, and migration reconciliation helpers.
use super::RehearsalError;
use crate::export::{export_domain, DomainExport};
use crate::journal::CheckpointEvidence;
use crate::snapshot::{
    create_verified_snapshot, fingerprint_file, open_read_only, require_distinct_physical_files,
    revalidate_distinct_physical_files, PhysicalFileIdentity, SnapshotError,
};
use grapt_store::migration::preflight::{Obstruction, StoreReadiness};
use grapt_store::{BoundDatabaseFile, MigrationOutcome};
use grapt_types::{ClockAuthority, DatabaseFingerprint, MigrationId};
use std::path::{Path, PathBuf};

const MAX_RECORDED_MIGRATIONS: usize = 64;
const MAX_INTERNAL_BACKUPS: usize = 8;

pub(super) fn normalized_destination(path: &Path) -> Result<PathBuf, RehearsalError> {
    if path.exists() {
        return std::fs::canonicalize(path)
            .map_err(SnapshotError::from)
            .map_err(RehearsalError::from);
    }
    let parent = path.parent().ok_or_else(|| {
        SnapshotError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "rollback destination has no parent",
        ))
    })?;
    let parent = std::fs::canonicalize(parent).map_err(SnapshotError::from)?;
    let name = path.file_name().ok_or_else(|| {
        SnapshotError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "rollback destination has no file name",
        ))
    })?;
    Ok(parent.join(name))
}

pub(super) fn ensure_snapshot(
    source: &Path,
    destination: &Path,
    expected: &DomainExport,
    stage: &'static str,
    create_if_absent: bool,
    compare_expected: bool,
) -> Result<(DatabaseFingerprint, DomainExport, PhysicalFileIdentity), RehearsalError> {
    let source_identity = PhysicalFileIdentity::required(source)?;
    let destination_identity = PhysicalFileIdentity::optional(destination)?;
    require_distinct_present(&[Some(&source_identity), destination_identity.as_ref()])?;
    if destination_identity.is_none() {
        if create_if_absent {
            let _ = create_verified_snapshot(source, destination)?;
        } else {
            return Err(SnapshotError::SourceAbsent(destination.to_path_buf()).into());
        }
    }
    let destination_identity = PhysicalFileIdentity::required(destination)?;
    revalidate_distinct_physical_files(&[&source_identity, &destination_identity])?;
    let (_, fingerprint) = fingerprint_file(destination)?;
    let connection = open_read_only(destination)?;
    let observed = export_domain(&connection)?;
    drop(connection);
    if compare_expected {
        compare_domain(stage, expected, &observed)?;
    }
    Ok((fingerprint, observed, destination_identity))
}

pub(super) fn require_distinct_present(
    identities: &[Option<&PhysicalFileIdentity>],
) -> Result<(), RehearsalError> {
    for (index, first) in identities.iter().enumerate() {
        let Some(first) = first else {
            continue;
        };
        for second in identities[index + 1..].iter().flatten() {
            require_distinct_physical_files(&[first, second])?;
        }
    }
    Ok(())
}

pub(super) fn compare_domain(
    stage: &'static str,
    expected: &DomainExport,
    observed: &DomainExport,
) -> Result<(), RehearsalError> {
    if expected == observed {
        return Ok(());
    }
    Err(RehearsalError::DomainMismatch {
        stage,
        expected: expected.digest_hex.clone(),
        observed: observed.digest_hex.clone(),
    })
}

pub(crate) fn compare_migrated_domain(
    expected: &DomainExport,
    observed: &DomainExport,
) -> Result<(), RehearsalError> {
    let fixed_surfaces_match = expected.schema == observed.schema
        && expected.events == observed.events
        && expected.event_sequences == observed.event_sequences
        && expected.non_legacy_events == observed.non_legacy_events
        && expected.adjunct.len() == observed.adjunct.len();
    let adjunct_matches = expected
        .adjunct
        .iter()
        .zip(&observed.adjunct)
        .all(|(before, after)| {
            before == after
                || (before.table == after.table
                    && grapt_store::export::EVENT_REPLAYABLE_TABLES
                        .contains(&before.table.as_str()))
                || allowed_empty_plugin_state_creation(before, after)
        });
    if fixed_surfaces_match && adjunct_matches {
        return Ok(());
    }
    Err(RehearsalError::DomainMismatch {
        stage: "post-migration",
        expected: expected.digest_hex.clone(),
        observed: observed.digest_hex.clone(),
    })
}

/// PLUGIN-COMPATIBILITY-01 may create exactly these tables, empty, where the
/// source database lacks them. A table the source already has, populated or
/// not, must match exactly.
pub(super) fn allowed_empty_plugin_state_creation(
    before: &crate::export::TableStateDigest,
    after: &crate::export::TableStateDigest,
) -> bool {
    before.table == after.table
        && matches!(
            before.table.as_str(),
            "credential" | "plugin_credential_owner" | "kv"
        )
        && before.absent
        && !after.absent
        && after.rows == 0
}

pub(super) fn rebuild_permission_projections(
    candidate: &BoundDatabaseFile,
    _candidate_path: &Path,
    replay_source: &Path,
    engine_version: &str,
) -> Result<(), RehearsalError> {
    let log = grapt_store::EventLog::open_read_only(replay_source)
        .map_err(|error| RehearsalError::PermissionReplaySource(error.to_string()))?;
    let mut store = candidate.open_store(engine_version)?;
    let _ = grapt_permission::PermissionHttpState::rebuild_from_event_log(&mut store, &log)?;
    Ok(())
}

pub(super) fn migrate_or_reconcile(
    candidate: &BoundDatabaseFile,
    path: &Path,
    backup_root: &Path,
    engine_version: &str,
    clock: &dyn ClockAuthority,
) -> Result<(), RehearsalError> {
    let should_migrate = match grapt_store::preflight_read_only(path) {
        StoreReadiness::Ready => false,
        StoreReadiness::MigrationNeeded(_) => true,
        StoreReadiness::QuarantinedOrCorrupt(Obstruction::Quarantine(_)) => true,
        other => return Err(RehearsalError::Readiness(format!("{other:?}"))),
    };
    if should_migrate {
        bound_internal_backups(path, backup_root)?;
        match candidate.migrate_with_clock(backup_root, engine_version, clock)? {
            MigrationOutcome::Applied { .. } | MigrationOutcome::AlreadyCurrent => {}
        }
    }
    match grapt_store::preflight_read_only(path) {
        StoreReadiness::Ready => Ok(()),
        other => Err(RehearsalError::NotReadyAfterMigration(format!("{other:?}"))),
    }
}

fn bound_internal_backups(database: &Path, root: &Path) -> Result<(), RehearsalError> {
    let stem = database
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prefix = format!("{stem}.pre-rust-migration.");
    let mut count = 0_usize;
    for entry in std::fs::read_dir(root).map_err(SnapshotError::from)? {
        let entry = entry.map_err(SnapshotError::from)?;
        let name = entry.file_name();
        let rendered = name.to_string_lossy();
        if rendered.starts_with(&prefix) && rendered.ends_with(".bak") {
            count = count.saturating_add(1);
        }
    }
    if count >= MAX_INTERNAL_BACKUPS {
        return Err(RehearsalError::TooManyInternalBackups {
            maximum: MAX_INTERNAL_BACKUPS,
        });
    }
    Ok(())
}

pub(super) fn read_applied_migrations(
    connection: &rusqlite::Connection,
) -> Result<Vec<MigrationId>, RehearsalError> {
    let mut statement = connection.prepare("SELECT id FROM rust_migration ORDER BY rowid")?;
    let mut rows = statement.query([])?;
    let mut migrations = Vec::new();
    while let Some(row) = rows.next()? {
        if migrations.len() == MAX_RECORDED_MIGRATIONS {
            return Err(RehearsalError::TooManyMigrations {
                maximum: MAX_RECORDED_MIGRATIONS,
            });
        }
        let value: String = row.get(0)?;
        let Some(migration) = MigrationId::new(value) else {
            return Err(RehearsalError::Readiness(
                "migration journal contains an empty identity".to_owned(),
            ));
        };
        migrations.push(migration);
    }
    Ok(migrations)
}

pub(super) fn validate_invocation_paths(
    evidence: &CheckpointEvidence,
    source: &Path,
    clone_path: &Path,
    backup_path: &Path,
    rollback_path: &Path,
) -> Result<(), RehearsalError> {
    if evidence.source_path == source
        && evidence.clone_path == clone_path
        && evidence.backup_path == backup_path
        && evidence.rollback_path == rollback_path
    {
        Ok(())
    } else {
        Err(RehearsalError::PathMismatch)
    }
}
