//! What a deletion still owes once its rows are gone.
//!
//! `secure_delete` zeroes the cells a deletion frees, but SQLite moves cells
//! between pages as it balances the tree, and a page can keep a copy of one it
//! moved in its unused space. Only rewriting the file clears those: `VACUUM`
//! copies the live rows into fresh pages. The WAL it leaves behind still holds
//! the old pages until a TRUNCATE checkpoint empties it.
//!
//! The rewrite runs on a connection of its own: `VACUUM` attaches a database,
//! which the writer's denial refuses, and its copy may not stay in memory as
//! the writer's temporary storage does. Run it while the writer is idle, so no
//! commit waits on a lock it cannot see.
use crate::persistence::migration_engine::discard_backups;
use crate::read_pool::ReadPoolError;
use crate::write::EventStore;
use crate::MigrationError;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

/// How long the last checkpoint waits for readers to leave.
const LEAVE: Duration = Duration::from_secs(2);

/// Why deleted text may still be in the store's files.
#[derive(Debug, thiserror::Error)]
pub enum RewriteError {
    #[error("the store file could not be rewritten after a deletion: {0}")]
    File(#[from] ReadPoolError),
    #[error("migration backups that hold deleted sessions could not be removed: {0}")]
    Backups(#[from] MigrationError),
}

impl EventStore {
    /// Rewrite the database file and empty its WAL, so neither holds a deleted
    /// row. False while a reader or another checkpoint is in the way: nothing
    /// is lost, and the caller tries again. Readers are never blocked. A
    /// memory database keeps no file.
    pub fn rewrite_file(&self) -> Result<bool, RewriteError> {
        match self.rewritten() {
            Err(ReadPoolError::Busy) => Ok(false),
            rewritten => Ok(rewritten?),
        }
    }

    fn rewritten(&self) -> Result<bool, ReadPoolError> {
        let Some(pool) = self.read_pool()? else {
            return Ok(true);
        };
        let connection = pool.open_bound(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.busy_timeout(Duration::ZERO)?;
        connection.pragma_update(None, "wal_autocheckpoint", 0)?;
        // The rewrite makes the WAL as large as the database. A reader that
        // held it there would have every later write refused, so none begins
        // while one is reading an older state.
        if !emptied(&connection)? {
            return Ok(false);
        }
        connection.execute_batch("VACUUM")?;
        connection.busy_timeout(LEAVE)?;
        Ok(emptied(&connection)?)
    }

    /// Remove the copies of this database its migrations left beside it. Each
    /// holds every Session deleted since. A memory database has none.
    pub fn discard_migration_backups(&self) -> Result<(), RewriteError> {
        let Some(pool) = self.read_pool()? else {
            return Ok(());
        };
        let database = pool.path();
        let beside = database.parent().unwrap_or(Path::new("."));
        Ok(discard_backups(database, beside)?)
    }
}

/// Whether a TRUNCATE checkpoint copied everything back and emptied the WAL.
fn emptied(connection: &Connection) -> rusqlite::Result<bool> {
    let busy: i64 =
        connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    Ok(busy == 0)
}
