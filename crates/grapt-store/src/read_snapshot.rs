//! Scoped read transactions on the existing read-only event-log owner.
use crate::persistence::governed::WriteGate;
use crate::EventLog;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, Statement};
use std::cell::Cell;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ReadSnapshotError {
    #[error("Invalid parameter name: read snapshot exceeds SQL or statement budget")]
    StatementBudget,
    #[error("{0}")]
    Prepare(#[source] rusqlite::Error),
    #[error("read snapshot is already active")]
    AlreadyActive,
    #[error("accounting requires an active read-only snapshot")]
    NotReadOnly,
    #[error("{0}")]
    Configure(#[from] rusqlite::Error),
    #[error("read snapshot begin failed: {0}")]
    Begin(#[source] rusqlite::Error),
    #[error("read snapshot hook cleanup failed: {0}")]
    Cleanup(#[source] rusqlite::Error),
    #[error("read snapshot release failed: {0}")]
    Release(#[source] rusqlite::Error),
}

impl From<ReadSnapshotError> for String {
    fn from(error: ReadSnapshotError) -> Self {
        error.to_string()
    }
}

/// Only prepared reads escape to the history reader, never the connection or
/// transaction handle. The owner ends the snapshot when its callback returns.
#[derive(Debug)]
pub struct ReadSnapshot<'a> {
    connection: &'a mut Connection,
    statements: Cell<u32>,
    active: bool,
    prior: Prior<'a>,
}

/// The authorizer a snapshot's own replaces, and so must hand back.
///
/// SQLite keeps one authorizer per connection and cannot report it, so the
/// owner of the replaced one is carried here: a pooled reader that went back
/// to its pool without its write gate would serve every later checkout
/// ungoverned.
#[derive(Debug, Clone, Copy)]
enum Prior<'a> {
    /// The event-log owner installs no authorizer of its own.
    Unguarded,
    /// A pooled store's write gate, reinstalled when the snapshot ends.
    Gate(&'a WriteGate),
}

impl ReadSnapshot<'_> {
    pub fn prepare(&self, sql: &str) -> rusqlite::Result<Statement<'_>> {
        // Existing callers use the SQLite statement API and diagnostic.
        if !self.reserve_statement(sql) {
            return Err(rusqlite::Error::InvalidParameterName(
                "read snapshot exceeds SQL or statement budget".into(),
            ));
        }
        self.connection.prepare(sql)
    }

    pub fn prepare_read(&self, sql: &str) -> Result<Statement<'_>, ReadSnapshotError> {
        if !self.reserve_statement(sql) {
            return Err(ReadSnapshotError::StatementBudget);
        }
        self.connection
            .prepare(sql)
            .map_err(ReadSnapshotError::Prepare)
    }

    fn reserve_statement(&self, sql: &str) -> bool {
        if sql.len() > 4096 || self.statements.get() == 128 {
            return false;
        }
        self.statements.set(self.statements.get() + 1);
        true
    }

    fn release_hooks(&mut self) -> rusqlite::Result<()> {
        let progress = self.connection.progress_handler(0, None::<fn() -> bool>);
        let authorization = match self.prior {
            Prior::Unguarded => self
                .connection
                .authorizer(None::<fn(AuthContext<'_>) -> Authorization>),
            Prior::Gate(gate) => gate.install(self.connection).or_else(|error| {
                // Fail closed: a connection that cannot get its gate back
                // refuses everything, including the rollback that would
                // return it to the pool, so its owner closes it.
                self.connection.authorizer(Some(deny_all))?;
                Err(error)
            }),
        };
        progress.and(authorization)
    }
}

impl Drop for ReadSnapshot<'_> {
    fn drop(&mut self) {
        // Normal completion reports cleanup failures below. Unwinding still
        // removes the denial before rolling back the owned read transaction.
        let _ = self.release_hooks();
        if self.active {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}

impl EventLog {
    /// Zero busy wait; at most 128 statements, 4096 SQL bytes per statement and
    /// ten million SQLite VM operations in one synchronous callback. The caller
    /// separately bounds returned rows/data; no cursor or transaction escapes.
    /// The callback's value is returned after the snapshot releases cleanly.
    pub fn read_snapshot<T>(
        &self,
        read: impl FnOnce(&ReadSnapshot<'_>) -> T,
    ) -> Result<T, ReadSnapshotError> {
        self.with_read_snapshot(|snapshot| Ok(read(snapshot)))
    }

    /// Run a fallible callback under the same snapshot bounds. The callback's
    /// error type also receives any failure to establish or release the snapshot.
    pub fn with_read_snapshot<T, E>(
        &self,
        read: impl FnOnce(&ReadSnapshot<'_>) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<ReadSnapshotError>,
    {
        let mut connection = self
            .conn
            .try_borrow_mut()
            .map_err(|_| ReadSnapshotError::AlreadyActive)?;
        if !connection.is_autocommit() {
            return Err(ReadSnapshotError::AlreadyActive.into());
        }
        connection
            .busy_timeout(Duration::ZERO)
            .map_err(ReadSnapshotError::Configure)?;
        connection
            .execute_batch("BEGIN DEFERRED")
            .map_err(ReadSnapshotError::Begin)?;
        let mut snapshot = ReadSnapshot::new(&mut connection, true, Prior::Unguarded)?;
        let result = read(&snapshot);
        let cleanup = snapshot.release_hooks();
        let rollback = snapshot.connection.execute_batch("ROLLBACK");
        snapshot.active = rollback.is_err();
        drop(snapshot);
        cleanup.map_err(ReadSnapshotError::Cleanup)?;
        rollback.map_err(ReadSnapshotError::Release)?;
        result
    }
}

impl<'a> ReadSnapshot<'a> {
    fn new(
        connection: &'a mut Connection,
        active: bool,
        prior: Prior<'a>,
    ) -> Result<Self, ReadSnapshotError> {
        let snapshot = Self {
            connection,
            statements: Cell::new(0),
            active,
            prior,
        };
        snapshot.connection.authorizer(Some(read_authorization))?;
        let mut callbacks_left = 10_000_u32;
        snapshot.connection.progress_handler(
            1000,
            Some(move || {
                callbacks_left = callbacks_left.saturating_sub(1);
                callbacks_left == 0
            }),
        )?;
        Ok(snapshot)
    }

    /// A snapshot on a pooled store's open read transaction. Its write gate
    /// is reinstalled when the snapshot ends, on every path.
    pub(in crate::persistence) fn pooled(
        connection: &'a mut Connection,
        gate: &'a WriteGate,
    ) -> Result<Self, ReadSnapshotError> {
        if connection.is_autocommit() || !connection.is_readonly(rusqlite::MAIN_DB)? {
            return Err(ReadSnapshotError::NotReadOnly);
        }
        Self::new(connection, false, Prior::Gate(gate))
    }
}

fn deny_all(_: AuthContext<'_>) -> Authorization {
    Authorization::Deny
}

fn read_authorization(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Read { .. } | AuthAction::Select | AuthAction::Recursive => {
            Authorization::Allow
        }
        AuthAction::Function {
            function_name: "length" | "count",
        } => Authorization::Allow,
        _ => Authorization::Deny,
    }
}
