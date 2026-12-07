//! Temporary storage stays in memory on every store connection. A statement
//! journal or sort that outgrows SQLite's page cache otherwise spills to a
//! temporary file on the system disk, wherever the database lives, and each
//! spill stalls the connection on that disk.
use rusqlite::Connection;

/// `PRAGMA temp_store` reads back 2 once this has run.
pub(in crate::persistence) fn keep_in_memory(connection: &Connection) -> rusqlite::Result<()> {
    connection.pragma_update(None, "temp_store", "MEMORY")
}

#[cfg(test)]
mod tests {
    use crate::{EventStore, OsRandomIds};
    use grapt_types::IdAuthority;
    use rusqlite::Connection;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn temp_store(connection: &Connection) -> rusqlite::Result<i64> {
        connection.pragma_query_value(None, "temp_store", |row| row.get(0))
    }

    #[test]
    fn writer_reader_and_snapshot_connections_keep_temporary_storage_in_memory() -> TestResult {
        let root = tempfile::tempdir()?;
        let path = root
            .path()
            .join(format!("{}.db", OsRandomIds::seed()?.mint().as_str()));
        let writer = EventStore::open(&path, "temp-store-fixture")?;
        assert_eq!(temp_store(writer.connection())?, 2, "writer");
        let pool = writer.read_pool()?.ok_or("a file store has a read pool")?;
        let lease = pool.checkout()?;
        assert_eq!(temp_store(lease.store().connection())?, 2, "read pool");
        drop(lease);
        let log = crate::log::EventLog::open_read_only(&path)?;
        let snapshot = log.read_only_connection()?;
        assert_eq!(temp_store(&snapshot)?, 2, "snapshot");
        Ok(())
    }
}
