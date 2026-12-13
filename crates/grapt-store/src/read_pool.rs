//! Bounded independent WAL snapshots for finite synchronous projections.
use crate::persistence::migration_engine::authority::DatabaseFileHandle;
use crate::{EpochError, EventStore, WriteError};
use rusqlite::{ErrorCode, OpenFlags};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;

/// The finite readers one pool lends at once.
pub const READ_CAPACITY: usize = 16;
/// How long a checkout waits for a free reader, and a reader for SQLite,
/// before the caller sees `Busy`; planning treats that as a capacity wait.
pub const READ_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum ReadPoolError {
    #[error("read capacity is busy; retry the request")]
    Busy,
    /// The store gateway admitting these readers is closing or closed.
    #[error("the store gateway is closed")]
    Closed,
    #[error("read pool mutex is poisoned")]
    Poisoned,
    #[error("database file identity: {0}")]
    Identity(#[from] std::io::Error),
    #[error("database path no longer names the open database")]
    Replaced,
    #[error("independent readers require WAL; database journal mode is {0}")]
    JournalMode(String),
    #[error(transparent)]
    Store(WriteError),
    #[error("read database: {0}")]
    Sqlite(rusqlite::Error),
}

impl From<rusqlite::Error> for ReadPoolError {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Self::Busy,
            _ => Self::Sqlite(error),
        }
    }
}

impl From<EpochError> for ReadPoolError {
    fn from(error: EpochError) -> Self {
        match error {
            EpochError::Sqlite(error) => error.into(),
            EpochError::ForeignEpoch { .. } | EpochError::CorruptAttribution { .. } => {
                Self::Store(WriteError::Epoch(error))
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReadPool {
    inner: Arc<Pool>,
}

#[derive(Debug)]
struct Pool {
    path: PathBuf,
    state: Mutex<State>,
    available: Condvar,
    /// Declared last: idle connections close before the file they share.
    file: DatabaseFileHandle,
}

#[derive(Debug, Default)]
struct State {
    used: usize,
    idle: Vec<EventStore>,
}

/// A reservation is returned even when opening fails or a projection unwinds.
#[derive(Debug)]
struct Reservation {
    pool: ReadPool,
    // The callback holds its own reference. The lease keeps this one until
    // the connection has released the pin and the reservation returns.
    admission: Option<Arc<OwnedSemaphorePermit>>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // A poisoned pool refuses every later checkout and finish with
        // `Poisoned`, so its count is never read again; recovering the guard
        // here would only hand a broken count back. Saturating: a drop while
        // unwinding must not panic a second time and abort the process.
        if let Ok(mut state) = self.pool.inner.state.lock() {
            state.used = state.used.saturating_sub(1);
        }
        self.pool.inner.available.notify_one();
    }
}

/// Keep a lease inside one blocking job, never across a network wait or await.
/// Finishing ends its transaction before caching the connection, so an idle
/// reader cannot retain a WAL pin and starve checkpoints. Unwinding closes it.
#[derive(Debug)]
#[must_use = "finish the finite projection before returning its reader capacity"]
pub struct ReadLease {
    store: EventStore,
    reservation: Reservation,
}

impl EventStore {
    /// Share one pool per writer. Anonymous memory stores keep their single
    /// connection; production file stores always use independent readers.
    pub fn read_pool(&self) -> Result<Option<ReadPool>, ReadPoolError> {
        if let Some(pool) = self.readers.get() {
            return Ok(pool.clone());
        }
        let file: String = self.connection().query_row(
            "SELECT file FROM pragma_database_list WHERE name='main'",
            [],
            |row| row.get(0),
        )?;
        let pool = if file.is_empty() {
            None
        } else {
            let path = PathBuf::from(file);
            // Bound to the file the writer opened, not to whatever the path
            // names now; `validate` refuses once the two differ.
            let file = match &self.file {
                crate::write::FileBinding::Bound(handle) => handle.clone(),
                crate::write::FileBinding::Unbound(reason) => {
                    return Err(ReadPoolError::Identity(std::io::Error::other(*reason)))
                }
            };
            Some(ReadPool {
                inner: Arc::new(Pool {
                    file,
                    path,
                    state: Mutex::new(State::default()),
                    available: Condvar::new(),
                }),
            })
        };
        let _ = self.readers.set(pool);
        Ok(self.readers.get().cloned().flatten())
    }
}

impl ReadPool {
    /// Whether the path still names the file this pool is bound to.
    pub(in crate::persistence) fn validate(&self) -> Result<(), ReadPoolError> {
        self.inner.file.revalidate()?;
        if !self.inner.file.identity().named_by(&self.inner.path)? {
            return Err(ReadPoolError::Replaced);
        }
        Ok(())
    }

    /// The path the pool was bound through; see [`Self::validate`].
    pub(in crate::persistence) fn path(&self) -> &std::path::Path {
        &self.inner.path
    }

    pub fn checkout(&self) -> Result<ReadLease, ReadPoolError> {
        self.checkout_within(|| READ_WAIT)
    }

    /// Check out a reader, waiting for a free one and for SQLite while pinning
    /// it no longer than `remaining` reports (capped at [`READ_WAIT`]). The
    /// caller owns the clock, so one with its own shorter deadline never
    /// leaves a blocking worker waiting after it has answered.
    pub fn checkout_within(
        &self,
        remaining: impl Fn() -> Duration,
    ) -> Result<ReadLease, ReadPoolError> {
        // The caller's clock runs before the pool lock is taken: a callback
        // that panics under it would poison the pool for every reader.
        let wait = remaining().min(READ_WAIT);
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ReadPoolError::Poisoned)?;
        let (mut state, _) = self
            .inner
            .available
            .wait_timeout_while(state, wait, |state| state.used == READ_CAPACITY)
            .map_err(|_| ReadPoolError::Poisoned)?;
        if state.used == READ_CAPACITY {
            return Err(ReadPoolError::Busy);
        }
        state.used += 1;
        let idle = state.idle.pop();
        drop(state);
        let reservation = Reservation {
            pool: self.clone(),
            admission: None,
        };
        self.validate()?;
        let store = match idle {
            Some(store) => store,
            None => self.connect(remaining().min(READ_WAIT))?,
        };
        store
            .connection()
            .busy_timeout(remaining().min(READ_WAIT))?;
        store.connection().execute_batch("BEGIN DEFERRED")?;
        // Pin the database now, before a projection makes its first query.
        if crate::validate_read_only(store.connection())?.is_none() {
            return Err(EpochError::CorruptAttribution {
                reason: "reader requires an initialized engine database".into(),
            }
            .into());
        }
        self.validate()?;
        // Once pinned, the projection's own queries keep the full wait.
        store.connection().busy_timeout(READ_WAIT)?;
        Ok(ReadLease { store, reservation })
    }

    /// Open another connection on the file this pool is bound to, through
    /// the same retained handle, checking the path still names it before and
    /// after the open and that SQLite's resolved name does too. SQLite opens
    /// by name, so a rename that races the open and is undone before the
    /// checks is not detected; any replacement still in place is refused.
    pub(in crate::persistence) fn open_bound(
        &self,
        flags: OpenFlags,
    ) -> Result<rusqlite::Connection, ReadPoolError> {
        self.validate()?;
        let connection = self.inner.file.open_sqlite(&self.inner.path, flags)?;
        self.validate()?;
        // The file SQLite actually opened, by the name it resolved. Read
        // from the handle, not by query, so it takes no lock and cannot wait.
        let opened = connection.path().ok_or(ReadPoolError::Replaced)?;
        if !self
            .inner
            .file
            .identity()
            .named_by(std::path::Path::new(opened))?
        {
            return Err(ReadPoolError::Replaced);
        }
        Ok(connection)
    }

    fn connect(&self, busy: Duration) -> Result<EventStore, ReadPoolError> {
        let connection = self.open_bound(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(busy)?;
        connection.pragma_update(None, "query_only", true)?;
        crate::persistence::temp_store::keep_in_memory(&connection)?;
        let journal: String =
            connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if journal != "wal" {
            return Err(ReadPoolError::JournalMode(journal));
        }
        let ids = crate::OsRandomIds::seed()
            .map_err(|error| ReadPoolError::Store(WriteError::InstanceSeed(error)))?;
        // Install normal query guards without schema preparation or election.
        let store = EventStore::guarded(connection, &ids)?;
        // A read inbox is already inside this pool's pin. Nested projections
        // reuse it instead of opening another pool or caching a cycle.
        let _ = store.readers.set(None);
        Ok(store)
    }
}

/// What a read reports about itself, so its reader is cached only after a
/// read that succeeded. A failed read may have met an I/O fault that left the
/// connection unable to reach the database; see [`ReadLease::discard`].
pub trait ReadOutcome {
    /// Whether the read failed, so its connection must not be reused.
    fn failed(&self) -> bool;
}

impl<T, E> ReadOutcome for Result<T, E> {
    fn failed(&self) -> bool {
        self.is_err()
    }
}

impl ReadOutcome for () {
    fn failed(&self) -> bool {
        false
    }
}

impl ReadOutcome for bool {
    fn failed(&self) -> bool {
        false
    }
}

impl ReadLease {
    pub(in crate::persistence) fn hold_admission(
        mut self,
        permit: Arc<OwnedSemaphorePermit>,
    ) -> Self {
        self.reservation.admission = Some(permit);
        self
    }

    pub fn store(&self) -> &EventStore {
        &self.store
    }
    pub fn store_mut(&mut self) -> &mut EventStore {
        &mut self.store
    }

    pub fn finish(self) -> Result<(), ReadPoolError> {
        let Self { store, reservation } = self;
        if let Err(error) = store.connection().execute_batch("ROLLBACK") {
            drop(store);
            return Err(error.into());
        }
        if let Err(error) = reservation.pool.validate() {
            drop(store);
            return Err(error);
        }
        reservation
            .pool
            .inner
            .state
            .lock()
            .map_err(|_| ReadPoolError::Poisoned)?
            .idle
            .push(store);
        Ok(())
    }

    /// Return the capacity without returning the connection.
    ///
    /// A reader whose projection failed cannot prove the connection still
    /// reaches the database: an I/O error can leave it pinned to a page it can
    /// no longer read while the transaction itself still rolls back. Idling it
    /// would hand that state to the next checkout, which then fails for a
    /// reason it never saw. Closing it costs one open on recovery and keeps the
    /// failure with the read that met it.
    pub fn discard(self) {
        // Dropping the store closes the connection; dropping the reservation
        // returns the capacity and wakes one waiter.
        drop(self);
    }
}
