//! Core migration contract types (`Migration` trait and `MigrationError`).
//!
//! Kept in a leaf module so concrete migration sets (`permission_revocation`,
//! `migrations`) can implement and bundle migrations without cycling back into
//! `migration`'s preflight and execution coordinator.

use grapt_types::MigrationId;
use rusqlite::Connection;
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum MigrationStepError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    SessionList(#[from] crate::session_list::SessionListImportError),
    #[error("permission_request has an unsupported pre-migration shape: {columns:?}")]
    PermissionRequestShape { columns: Vec<String> },
    #[error("{table} has an unsupported shape")]
    PermissionRevocationShape { table: &'static str },
    #[cfg(test)]
    #[error("{0}")]
    Interrupted(&'static str),
}

#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Epoch(#[from] crate::epoch::EpochError),
    #[error("backup io: {0}")]
    Backup(#[from] std::io::Error),
    #[error("backup destination already exists: {0}")]
    BackupDestinationExists(PathBuf),
    #[error("backup failed integrity check: {0}")]
    BackupIntegrity(String),
    #[error("duplicate migration id supplied: {0}")]
    DuplicateSupplied(MigrationId),
    #[error("database records migration {0} unknown to this build; a newer engine owns it")]
    UnknownRecorded(MigrationId),
    #[error("migration {id} failed: {message}")]
    Failed {
        id: MigrationId,
        #[source]
        message: Box<MigrationStepError>,
    },
    #[error("snapshot became stale: another connection committed between validation/backup and migration; refusing without mutation")]
    SnapshotStale,
    #[error("the authorized migration plan no longer matches the database")]
    AuthorizedPlanStale,
    #[error("the observed backup location is not authorized for this migration")]
    BackupAuthorityRefused,
    #[error("the database path no longer names the classified file")]
    PathIdentityChanged,
    #[error("database file identity could not be read: {0}")]
    FileIdentity(#[source] std::io::Error),
    #[error(transparent)]
    Quarantine(#[from] crate::quarantine::QuarantineError),
    /// A production migration's identity literal did not satisfy
    /// [`MigrationId`]'s non-empty rule.
    ///
    /// Structurally unreachable — the literals in [`crate::migrations`] are
    /// non-empty constants — but REPRESENTED rather than resolved by an
    /// assertion, because this crate denies `unwrap`/`expect` precisely so an
    /// impossible branch refuses instead of aborting.
    #[error("migration identity literal {literal:?} is not a valid MigrationId")]
    InvalidMigrationIdentity { literal: &'static str },
    /// Produced only by the `cfg(test)`-sealed crash-cut seam.
    #[cfg(test)]
    #[error("migration run interrupted at the {0} cut point")]
    Interrupted(&'static str),
}

/// One schema migration. `up` runs inside the transaction that also records
/// the id — the two commit or roll back together.
pub trait Migration {
    fn id(&self) -> MigrationId;
    /// Read-only preflight executed before a rollback backup is created.
    /// A migration with bounded source requirements must refuse here, not
    /// after backup creation or after its transaction has begun.
    fn validate(&self, _conn: &Connection) -> Result<(), MigrationStepError> {
        Ok(())
    }
    fn up(&self, tx: &rusqlite::Transaction<'_>) -> Result<(), MigrationStepError>;
}
