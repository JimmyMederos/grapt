//! The async face of the one writer. A dedicated OS thread owns the writer
//! [`EventStore`]; async callers hand it `Send + 'static` closures through a
//! bounded queue and await the answer, so no SQLite transaction or store
//! borrow ever lives on an async task.
//!
//! Each write runs in a transaction of its own, `BEGIN IMMEDIATE .. COMMIT`
//! under the durability it asks for, so a write can only ever affect itself.
//! Its answer and its live notices are released only after its commit.
//! Writes are not grouped: a closure holds the whole connection, and no
//! closure may share a transaction with another. Each write's closure runs
//! under one savepoint inside its transaction; if that savepoint is gone
//! when the closure returns, the closure ended the transaction (or began
//! another) and the write gets [`GatewayError::OutcomeUnknown`]. Savepoints
//! a closure opens inside its own transaction are its own scope, as they are
//! under [`EventStore::governed_transaction`]. `wal_autocheckpoint` is off
//! on the writer; a separate thread copies the WAL back with PASSIVE
//! checkpoints so commits never pay for it. Before each job the writer cuts
//! a WAL grown past [`GatewayConfig::wal_cap_bytes`], and refuses the job if
//! a reader still holds it there. Reads use the store's
//! [`crate::read_pool::ReadPool`] on Tokio's blocking pool.
//!
//! Async entrypoints need a Tokio runtime only for `spawn_blocking`; the
//! queue and the read admission have no timer, so either refuses at once
//! when full.
//!
//! [`GatewayError::OutcomeUnknown`]: crate::gateway::GatewayError::OutcomeUnknown
//! [`GatewayConfig::wal_cap_bytes`]: crate::gateway::GatewayConfig::wal_cap_bytes
use crate::notify::CommittedNotices;
use crate::read_pool::{ReadPoolError, READ_CAPACITY};
use crate::{EventStore, GovernedTransaction};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::{self, ThreadId};
use tokio::sync::{mpsc, oneshot};

mod checkpoint;
mod job;
mod read;
mod wal_cap;
mod writer;
mod writer_stop;

#[cfg(test)]
mod tests;

pub use checkpoint::CheckpointStats;
pub use job::project_read_only;
use job::{Exclusive, ExclusiveReply, Job, Write};
pub use read::AdmittedReaders;
use read::Readers;
pub use writer_stop::{RollbackContext, TransactionCleanupError, WriterStop};

/// How a write's transaction commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// `synchronous=FULL`: the commit survives power loss before it answers.
    /// Effect intents and authority writes require this.
    Full,
    /// `synchronous=NORMAL`: streaming content, block openings and usage only;
    /// the store refuses an intent written here.
    Normal,
}

/// File reads admitted at once by default, running or waiting.
const DEFAULT_READS: usize = 4 * READ_CAPACITY;

/// The WAL size past which the writer cuts it before the next job.
const DEFAULT_WAL_CAP_BYTES: u64 = 64 * 1024 * 1024;

/// Bounds the gateway admits work under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayConfig {
    /// Writes and exclusive jobs waiting for the writer at once.
    pub queue: usize,
    /// File reads admitted at once, running or waiting for a blocking thread.
    pub reads: usize,
    /// The `-wal` size past which the writer runs a TRUNCATE checkpoint
    /// before its next job. A job the cut cannot bring under it, because a
    /// reader still holds the WAL, is refused with
    /// [`GatewayError::StorageStalled`] before it begins.
    pub wal_cap_bytes: u64,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            queue: 256,
            reads: DEFAULT_READS,
            wal_cap_bytes: DEFAULT_WAL_CAP_BYTES,
        }
    }
}

/// Why the gateway did not deliver an answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewayError {
    /// Storage is not keeping up: the writer's queue or the read admission
    /// is full, or a reader holds the WAL past its cap so the writer could
    /// not cut it. Nothing was committed; retry after backing off.
    #[error("storage is stalled: admission is full or a reader holds the WAL past its cap; nothing was committed")]
    StorageStalled,
    /// Another connection holds the database lock, or every reader is lent
    /// out. Nothing was committed; retry the request.
    #[error("database is busy; nothing was committed")]
    Busy,
    /// The gateway is closing or closed, or the writer stopped; the work
    /// never ran.
    #[error("the store gateway is closed")]
    Closed,
    /// A job tried to submit work to the writer thread it already occupies.
    #[error("cannot submit work to the store gateway from its own writer thread")]
    WriterReentry,
    /// The work panicked. A write's transaction was rolled back; a read
    /// changed nothing.
    #[error("the work panicked and was rolled back")]
    Panicked,
    /// An exclusive job panicked. Anything it committed before panicking
    /// stays committed; a transaction it left open was rolled back.
    #[error("the exclusive job panicked; what it committed before that stays committed")]
    ExclusivePanicked,
    /// An exclusive job returned with a transaction still open. That
    /// transaction was rolled back; anything it committed earlier stays.
    #[error("the exclusive job left a transaction open; it was rolled back")]
    LeftOpen,
    /// The write's transaction ended or was rolled back while its work ran,
    /// for example by raw transaction control or an `ON CONFLICT ROLLBACK`.
    /// What the work wrote before or after that is not known, and none of
    /// its live notices are published; read the store before retrying.
    #[error("the write's transaction ended while it ran; what it wrote is unknown")]
    OutcomeUnknown,
    /// SQLite refused the transaction; nothing in it was committed.
    #[error("storage failed; nothing was committed: {0}")]
    Storage(String),
    /// SQLite refused the transaction; nothing in it was committed.
    #[error(transparent)]
    SqliteStorage(SqliteStorageError),
    /// The writer could not return its connection to a clean state and
    /// stopped. What earlier jobs committed stays committed; queued work
    /// is answered with [`GatewayError::Closed`].
    #[error("the store writer stopped: {0}")]
    WriterStopped(#[source] WriterStop),
    /// The writer finished but could not hand the store back as it arrived.
    #[error("the store could not be handed back: {0}")]
    Close(String),
    /// A read could not be served.
    #[error("read failed: {0}")]
    Read(String),
    /// The writer could not be started.
    #[error("store gateway did not start: {0}")]
    Start(String),
}

impl GatewayError {
    /// Whether this answer guarantees the work committed nothing. It is
    /// conservative: every other answer is treated as an unknown outcome,
    /// including some that did roll back, such as a panic reported after a
    /// confirmed rollback. A panic or a stopped writer can also follow a
    /// COMMIT, so a caller must read the store before it repeats the write.
    pub fn nothing_committed(&self) -> bool {
        matches!(
            self,
            Self::StorageStalled
                | Self::Busy
                | Self::Closed
                | Self::WriterReentry
                | Self::Storage(_)
                | Self::SqliteStorage(_)
        )
    }

    fn sqlite(error: rusqlite::Error) -> Self {
        if sqlite_is_busy(&error) {
            Self::Busy
        } else {
            Self::SqliteStorage(SqliteStorageError(Arc::new(error)))
        }
    }
}

fn sqlite_is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// The original SQLite failure shared by clones of a gateway error.
#[derive(Debug, Clone)]
pub struct SqliteStorageError(Arc<rusqlite::Error>);

impl std::fmt::Display for SqliteStorageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "storage failed; nothing was committed: {}",
            self.0
        )
    }
}

impl std::error::Error for SqliteStorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl PartialEq for SqliteStorageError {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_string() == other.0.to_string()
    }
}

impl Eq for SqliteStorageError {}

impl From<ReadPoolError> for GatewayError {
    fn from(error: ReadPoolError) -> Self {
        match error {
            ReadPoolError::Busy => Self::Busy,
            ReadPoolError::Closed => Self::Closed,
            ReadPoolError::Poisoned
            | ReadPoolError::Identity(_)
            | ReadPoolError::Replaced
            | ReadPoolError::JournalMode(_)
            | ReadPoolError::Store(_)
            | ReadPoolError::Sqlite(_) => Self::Read(error.to_string()),
        }
    }
}

/// A write that did not commit.
#[derive(Debug, thiserror::Error)]
pub enum WriteFailure<E> {
    /// The work returned `Err`; its transaction was rolled back.
    #[error("write refused: {0}")]
    Refused(E),
    #[error(transparent)]
    Gateway(GatewayError),
}

/// A committed write: the work's value and the live notices its facts
/// minted, publishable because the commit has happened.
#[derive(Debug)]
pub struct Committed<R> {
    pub value: R,
    pub notices: CommittedNotices,
}

/// Owns the writer and checkpoint threads. Drop or [`Self::close`] stops
/// them after the queued work has run.
#[derive(Debug)]
pub struct StoreGateway {
    handle: GatewayHandle,
    writer: writer::Thread,
}

/// A cheap, cloneable way to submit work to a running [`StoreGateway`].
#[derive(Debug, Clone)]
pub struct GatewayHandle {
    jobs: mpsc::Sender<Job>,
    writer: ThreadId,
    readers: Option<Readers>,
    checkpoints: Arc<checkpoint::State>,
    admission: Arc<Admission>,
}

/// Whether the gateway still admits work. Admissions share the lock and
/// closing takes it alone, so no write or read enters after `close` begins.
/// Closing is never undone: every handle refuses new work from then on, even
/// if the `close` call itself is cancelled, or the writer thread died.
///
/// A poisoned lock is closed. Nothing the gateway runs under it can panic,
/// so poison means its state is unknown, and unknown admits nothing.
#[derive(Debug, Default)]
struct Admission {
    closed: RwLock<bool>,
    closing: AtomicBool,
}

impl Admission {
    /// Hand `item` to `admit` unless closing, holding the lock while it
    /// runs. `admit` is the gateway's own non-blocking hand-off, never caller
    /// code. A refused item comes back to the caller, so it is dropped only
    /// after the lock is released: its captures are caller code, and their
    /// `Drop` may re-enter the gateway.
    fn admit<I, T>(
        &self,
        item: I,
        admit: impl FnOnce(I) -> Result<T, (GatewayError, I)>,
    ) -> Result<T, (GatewayError, I)> {
        let closed = match self.closed.read() {
            Ok(closed) if !*closed => closed,
            Ok(_) | Err(_) => return Err((GatewayError::Closed, item)),
        };
        let admitted = admit(item);
        drop(closed);
        admitted
    }

    fn close(&self) {
        // A poisoned lock already refuses every admission.
        if let Ok(mut closed) = self.closed.write() {
            *closed = true;
        }
        self.closing.store(true, Ordering::Release);
    }

    /// Lock-free view for the threads that only need to notice closing.
    fn closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }
}

impl StoreGateway {
    /// Take ownership of the writer store and start its threads. Turns off
    /// the store's automatic checkpoint; the checkpoint thread replaces it.
    pub fn start(store: EventStore, config: GatewayConfig) -> Result<Self, GatewayError> {
        if config.queue == 0 || config.reads == 0 || config.wal_cap_bytes == 0 {
            return Err(GatewayError::Start(
                "queue, read and WAL bounds must be at least one".into(),
            ));
        }
        let admission = Arc::new(Admission::default());
        let readers = store
            .read_pool()?
            .map(|pool| Readers::new(pool, config.reads, Arc::clone(&admission)))
            .transpose()?;
        let checkpoints = Arc::new(checkpoint::State::default());
        let (jobs, queue) = mpsc::channel(config.queue);
        let writer = writer::Thread::spawn(
            store,
            queue,
            Arc::clone(&admission),
            readers.as_ref().map(Readers::pool),
            Arc::clone(&checkpoints),
            config.wal_cap_bytes,
        )?;
        Ok(Self {
            handle: GatewayHandle {
                jobs,
                writer: writer.id(),
                readers,
                checkpoints,
                admission,
            },
            writer,
        })
    }

    pub fn handle(&self) -> GatewayHandle {
        self.handle.clone()
    }

    /// Stop admitting work, wait for admitted reads, let the writes already
    /// queued finish, and return the store with its automatic checkpoint
    /// restored. Every handle is refused with [`GatewayError::Closed`] from
    /// the moment this starts. Closing cannot be undone: if this call is
    /// cancelled, handles stay refused and the writer and checkpoint threads
    /// still exit once the queue drains. Dropping the gateway without
    /// closing keeps the writer serving until the last handle drops.
    pub async fn close(self) -> Result<EventStore, GatewayError> {
        let Self { handle, writer } = self;
        handle.admission.close();
        // Wake an idle writer. A full queue means the writer is busy, and it
        // checks the closing flag after every job.
        let _ = handle.jobs.try_send(Job::Close);
        if let Some(readers) = &handle.readers {
            readers.fence().await;
        }
        drop(handle);
        tokio::task::spawn_blocking(move || writer.join())
            .await
            .map_err(|_| GatewayError::Panicked)?
    }
}

/// Run a blocking wait without parking a multi-thread runtime's worker. A
/// current-thread runtime cannot move its tasks, so there it waits in place.
fn off_worker<T>(wait: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(wait)
        }
        _ => wait(),
    }
}

impl GatewayHandle {
    /// Commit `work` with [`Durability::Full`].
    pub async fn write_full<R, E, F>(&self, work: F) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        self.write(Durability::Full, work).await
    }

    /// Commit `work` with [`Durability::Normal`].
    pub async fn write_normal<R, E, F>(&self, work: F) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        self.write(Durability::Normal, work).await
    }

    /// Run `work` in a transaction of its own. A write whose caller stopped
    /// waiting before it began is skipped, never run.
    pub async fn write<R, E, F>(
        &self,
        durability: Durability,
        work: F,
    ) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        let job = Job::Run(Box::new(Write::new(durability, work, reply)));
        self.admit(job).map_err(WriteFailure::Gateway)?;
        answer
            .await
            .map_err(|_| WriteFailure::Gateway(GatewayError::Closed))?
    }

    /// Run `work` alone on the writer thread with the store itself, outside
    /// any transaction: election, migration, configuration.
    pub async fn exclusive<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        self.admit(Job::Exclusive(Box::new(Exclusive::new(
            work,
            ExclusiveReply::Async(reply),
        ))))?;
        answer.await.map_err(|_| GatewayError::Closed)?
    }

    /// Run an exclusive job from a synchronous port. The caller blocks until
    /// the dedicated writer replies, using the same bounded job queue.
    ///
    /// Called on a multi-thread Tokio worker, the wait first hands that
    /// worker's other tasks to another thread, so a synchronous port reached
    /// from async code never parks the runtime under the writer's queue.
    pub fn exclusive_blocking<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: Send + 'static,
    {
        let (reply, answer) = std::sync::mpsc::sync_channel(1);
        self.admit(Job::Exclusive(Box::new(Exclusive::new(
            work,
            ExclusiveReply::Blocking(reply),
        ))))?;
        off_worker(|| answer.recv()).map_err(|_| GatewayError::Closed)?
    }

    /// Run `work` against an independent WAL snapshot on Tokio's blocking
    /// pool, admitted under [`GatewayConfig::reads`]; a full admission
    /// refuses with [`GatewayError::StorageStalled`]. A read whose caller
    /// stopped waiting before its callback began is skipped. A memory store
    /// has no independent readers, so its reads queue on the writer like an
    /// exclusive job.
    pub async fn read<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: crate::read_pool::ReadOutcome + Send + 'static,
    {
        match &self.readers {
            Some(readers) => readers.read(work).await,
            None => self.exclusive(work).await,
        }
    }

    /// Admit a synchronous projection on a WAL reader. The slot is held
    /// until the callback has returned and the lease is finished or dropped.
    pub fn project_pooled<R>(
        &self,
        project: impl FnOnce(crate::read_pool::ReadLease) -> R,
    ) -> Result<R, GatewayError> {
        self.readers
            .as_ref()
            .ok_or_else(|| GatewayError::Read("no independent read snapshot is available".into()))?
            .project(project)
    }

    /// Reader checkouts under this gateway's admission, for synchronous
    /// projections that wait on their own deadline. `None` for a memory
    /// store, which has no independent readers.
    pub fn admitted_readers(&self) -> Option<AdmittedReaders> {
        self.readers.clone().map(AdmittedReaders::new)
    }

    /// Empty the WAL after a deletion: its older frames still hold the deleted
    /// text. Blocks for at most `wait`, and never the writer; false when a
    /// reader held the WAL that long, and the checkpoint thread keeps trying.
    pub fn scrub_wal_blocking(&self, wait: std::time::Duration) -> bool {
        off_worker(|| self.checkpoints.scrub(wait))
    }

    /// What the checkpoint thread has done so far.
    pub fn checkpoints(&self) -> CheckpointStats {
        self.checkpoints.stats()
    }

    /// Jobs waiting for the writer now.
    pub fn queued(&self) -> usize {
        self.jobs.max_capacity() - self.jobs.capacity()
    }

    fn admit(&self, job: Job) -> Result<(), GatewayError> {
        if thread::current().id() == self.writer {
            return Err(GatewayError::WriterReentry);
        }
        let admitted = self.admission.admit(job, |job| {
            self.jobs.try_send(job).map_err(|error| match error {
                mpsc::error::TrySendError::Full(job) => (GatewayError::StorageStalled, job),
                mpsc::error::TrySendError::Closed(job) => (GatewayError::Closed, job),
            })
        });
        // The lock is released here; a refused job drops outside it.
        admitted.map_err(|(error, refused)| {
            drop(refused);
            error
        })
    }
}
