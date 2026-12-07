//! A database path bound to one physical file handle across migration and store
//! open boundaries.

use crate::migrations::ProductionMigrations;
use crate::persistence::migration_contract::MigrationError;
use crate::persistence::migration_engine::authority::{
    database_file_handle, validate_bound_path, DatabaseFileHandle,
};
use crate::persistence::migration_engine::{apply_bound_with_clock, MigrationOutcome};
use crate::persistence::write_error::WriteError;
use crate::write::{EventStore, ExistingOpenError};
use grapt_types::ClockAuthority;
use std::fs::File;
use std::path::{Path, PathBuf};

/// A database path bound to one physical file handle across migration and store
/// open boundaries.
///
/// Windows also uses the path while the retained handle denies delete/rename
/// sharing. Every path must still name the retained physical file at the owned
/// open boundaries.
#[derive(Debug)]
pub struct BoundDatabaseFile {
    path: PathBuf,
    handle: DatabaseFileHandle,
}

#[derive(Debug, thiserror::Error)]
pub enum BoundDatabaseError {
    #[error("database file identity could not be established: {0}")]
    Identity(#[source] std::io::Error),
    #[error("database path no longer names the bound physical file")]
    PathIdentityChanged,
    #[error(transparent)]
    Migration(#[from] MigrationError),
    #[error(transparent)]
    Open(#[from] WriteError),
}

impl BoundDatabaseFile {
    /// Bind the file `path` names. The descriptor this process already holds
    /// for that file is shared; one is opened only when none is held.
    pub fn open(path: &Path) -> Result<Self, BoundDatabaseError> {
        let handle = database_file_handle(path).map_err(BoundDatabaseError::Identity)?;
        Self::bind(path, handle)
    }

    /// Bind an already-open `file`, such as a freshly created candidate. To
    /// bind an existing path, prefer [`BoundDatabaseFile::open`]: on Unix,
    /// closing `file` would drop the POSIX locks SQLite holds on it in this
    /// process, so while the file is already held, `file` stays open beside
    /// the shared descriptor until the last handle on the file is dropped.
    pub fn from_file(path: &Path, file: File) -> Result<Self, BoundDatabaseError> {
        let handle = DatabaseFileHandle::from_file(file).map_err(BoundDatabaseError::Identity)?;
        Self::bind(path, handle)
    }

    fn bind(path: &Path, handle: DatabaseFileHandle) -> Result<Self, BoundDatabaseError> {
        validate_bound_path(path, &handle).map_err(|error| match error {
            MigrationError::PathIdentityChanged => BoundDatabaseError::PathIdentityChanged,
            MigrationError::FileIdentity(source) => BoundDatabaseError::Identity(source),
            other => BoundDatabaseError::Migration(other),
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            handle,
        })
    }

    pub fn migrate_with_clock(
        &self,
        backup_dir: &Path,
        engine_version: &str,
        clock: &dyn ClockAuthority,
    ) -> Result<MigrationOutcome, BoundDatabaseError> {
        let migrations = ProductionMigrations::load()?;
        apply_bound_with_clock(
            &self.path,
            backup_dir,
            engine_version,
            migrations.as_slice().as_slice(),
            clock,
            &self.handle,
        )
        .map_err(|error| match error {
            MigrationError::PathIdentityChanged => BoundDatabaseError::PathIdentityChanged,
            MigrationError::FileIdentity(source) => BoundDatabaseError::Identity(source),
            other => BoundDatabaseError::Migration(other),
        })
    }

    /// Open a store on the bound file. The store shares this binding's
    /// descriptor, so either may be dropped first.
    pub fn open_store(&self, engine_version: &str) -> Result<EventStore, BoundDatabaseError> {
        let ids = crate::ids::OsRandomIds::seed().map_err(WriteError::from)?;
        match EventStore::open_existing_with_ids(
            &self.path,
            self.handle.clone(),
            engine_version,
            &ids,
        ) {
            Ok(store) => Ok(store),
            Err(ExistingOpenError::Identity(source)) => Err(BoundDatabaseError::Identity(source)),
            Err(ExistingOpenError::Replaced) => Err(BoundDatabaseError::PathIdentityChanged),
            Err(ExistingOpenError::Sqlite(error)) => {
                Err(BoundDatabaseError::Open(WriteError::Sqlite(error)))
            }
            Err(ExistingOpenError::Open(error)) => Err(BoundDatabaseError::Open(error)),
        }
    }
}
