//! The writer's WAL cut. The checkpoint thread copies the WAL back, but only
//! a TRUNCATE checkpoint shrinks the file, and one that readers keep busy
//! grows without bound. So before each job, a writer whose `-wal` has passed
//! its cap runs TRUNCATE itself, without a busy wait. The writer is between
//! jobs, so no frame is added while the cut runs. If a reader still holds
//! the WAL past the cap, the job is refused before it begins, and the next
//! job tries the cut again.
//!
//! The `-wal` is found beside the database path, so the path is first
//! checked to still name the file the readers are bound to. A path that a
//! rename or replacement has moved, or a WAL whose size cannot be read,
//! refuses the job as a storage failure; only an absent WAL beside the bound
//! file counts as empty.
use super::checkpoint::State;
use super::GatewayError;
use crate::read_pool::ReadPool;
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug)]
pub(super) struct WalCap {
    /// The bound database and its `-wal`; a memory database has neither.
    files: Option<Files>,
    bytes: u64,
}

#[derive(Debug)]
struct Files {
    /// Carries the retained identity of the file the path must still name.
    database: ReadPool,
    wal: PathBuf,
}

/// Why the writer does not run its next job.
pub(super) enum Refusal {
    /// The job is answered with this; nothing began.
    Refused(GatewayError),
    /// The writer's busy wait could not be put back; it must stop.
    Stop(String),
}

impl WalCap {
    /// A file database is bound through its readers; one without them, a
    /// memory database, has no WAL to cap.
    pub(super) fn new(readers: Option<&ReadPool>, bytes: u64) -> Self {
        let files = readers.map(|pool| {
            let mut wal = pool.path().as_os_str().to_owned();
            wal.push("-wal");
            Files {
                database: pool.clone(),
                wal: PathBuf::from(wal),
            }
        });
        Self { files, bytes }
    }

    /// Whether the next job may run, cutting the WAL first if it has passed
    /// the cap. The cut holds the checkpoint lock, so a PASSIVE pass on the
    /// checkpoint thread cannot make it busy.
    pub(super) fn admit(&self, connection: &Connection, state: &State) -> Result<(), Refusal> {
        let Some(files) = &self.files else {
            return Ok(());
        };
        if self.within(files)? {
            return Ok(());
        }
        let pass = state.pass().ok_or_else(|| {
            Refusal::Stop("a WAL checkpoint panicked under the checkpoint lock".into())
        })?;
        let reset = truncate(connection);
        drop(pass);
        let reset = reset?;
        state.cut(!reset);
        if reset && self.within(files)? {
            return Ok(());
        }
        state.stall();
        Err(Refusal::Refused(GatewayError::StorageStalled))
    }

    /// Whether the WAL beside the bound database is within the cap.
    fn within(&self, files: &Files) -> Result<bool, Refusal> {
        files
            .database
            .validate()
            .map_err(|error| unmeasured(files.database.path(), &error))?;
        match std::fs::metadata(&files.wal) {
            Ok(metadata) => Ok(metadata.len() <= self.bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(unmeasured(&files.wal, &error)),
        }
    }
}

fn unmeasured(path: &Path, error: &dyn std::fmt::Display) -> Refusal {
    Refusal::Refused(GatewayError::Storage(format!(
        "the WAL size cannot be measured: {}: {error}",
        path.display()
    )))
}

/// One TRUNCATE checkpoint with no busy wait. True when the WAL was reset
/// and truncated; false when a reader, or another connection's lock, kept
/// it. The writer's own busy wait is restored afterwards.
fn truncate(connection: &Connection) -> Result<bool, Refusal> {
    let storage = |error: &dyn std::fmt::Display| {
        Refusal::Refused(GatewayError::Storage(format!("WAL cut: {error}")))
    };
    let waited: i64 = connection
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .map_err(|error| storage(&error))?;
    let waited = Duration::from_millis(u64::try_from(waited).map_err(|error| storage(&error))?);
    connection
        .busy_timeout(Duration::ZERO)
        .map_err(|error| storage(&error))?;
    let row = connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        row.get::<_, i64>(0)
    });
    connection.busy_timeout(waited).map_err(|error| {
        Refusal::Stop(format!(
            "the writer's busy wait could not be restored: {error}"
        ))
    })?;
    match row {
        Ok(busy) => Ok(busy == 0),
        Err(error) => match GatewayError::sqlite(&error) {
            GatewayError::Busy => Ok(false),
            _ => Err(storage(&error)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{Refusal, State, WalCap};
    use crate::EventStore;
    use rusqlite::Connection;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn admit(cap: &WalCap) -> Result<Result<(), Refusal>, rusqlite::Error> {
        Ok(cap.admit(&Connection::open_in_memory()?, &State::default()))
    }

    #[test]
    fn the_wal_is_measured_beside_the_bound_database() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = EventStore::open(&root.path().join("events.db"), "wal-cap-fixture")?;
        let pool = store.read_pool()?.ok_or("a file store has readers")?;
        assert!(admit(&WalCap::new(Some(&pool), u64::MAX))?.is_ok());
        Ok(())
    }

    /// Renaming a directory with open files is a Unix operation.
    #[cfg(unix)]
    #[test]
    fn a_moved_or_unreadable_wal_is_a_storage_failure() -> TestResult {
        use super::Files;
        use crate::gateway::GatewayError;
        let storage = |answer| matches!(answer, Err(Refusal::Refused(GatewayError::Storage(_))));
        let root = tempfile::tempdir()?;
        let directory = root.path().join("store");
        std::fs::create_dir(&directory)?;
        let path = directory.join("events.db");
        let store = EventStore::open(&path, "wal-cap-fixture")?;
        let pool = store.read_pool()?.ok_or("a file store has readers")?;
        // Reading the WAL fails with an error other than absence.
        let unreadable = WalCap {
            files: Some(Files {
                database: pool.clone(),
                wal: path.join("events.db-wal"),
            }),
            bytes: u64::MAX,
        };
        assert!(storage(admit(&unreadable)?), "unreadable WAL");
        // The directory moves and a new database takes the old path: the
        // WAL there is not this store's.
        let cap = WalCap::new(Some(&pool), u64::MAX);
        std::fs::rename(&directory, root.path().join("moved"))?;
        std::fs::create_dir(&directory)?;
        drop(EventStore::open(&path, "wal-cap-replacement")?);
        assert!(storage(admit(&cap)?), "replaced database path");
        drop(store);
        Ok(())
    }
}
