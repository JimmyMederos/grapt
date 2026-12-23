//! Async access to the inbox through the store gateway. The writer thread
//! of [`StoreGateway`] owns the store. Each job borrows it as an
//! [`Inbox`], so no inbox mutex or store borrow is ever held on an async
//! task. Reads run on pooled WAL snapshots.
use crate::inbox::admission::{Inbox, InboxError, ReadOnlyStore};
use grapt_store::gateway::{
    self, Committed, Durability, GatewayConfig, GatewayError, GatewayHandle, StoreGateway,
    WriteFailure,
};
use grapt_store::read_pool::ReadLease;
use grapt_store::{EventStore, GovernedTransaction};
use std::sync::Arc;

/// The inbox as the writer thread lends it to one job.
pub type LentInbox<'s> = Inbox<&'s mut EventStore>;

/// The inbox a read sees: its reads only, never its store.
pub type ReadInbox<'s> = Inbox<ReadOnlyStore<'s>>;

/// The inbox a snapshot projection sees. Its store is exposed for reads,
/// and the database refuses writes on it: a pooled reader's connection is
/// read-only, and a memory store's writer runs it under `query_only`.
pub type SnapshotInbox<'s> = Inbox<&'s mut EventStore>;

/// Why the inbox gateway did not start.
#[derive(Debug, thiserror::Error)]
pub enum InboxGatewayStartError {
    #[error(transparent)]
    Gateway(#[from] GatewayError),
    /// The inbox tables could not be created or checked; the store is
    /// dropped.
    #[error(transparent)]
    Inbox(#[from] InboxError),
}

/// Owns the store gateway the inbox runs on. [`Self::close`] stops it after
/// the queued work has run and hands the store back.
#[derive(Debug)]
pub struct InboxGatewayOwner {
    gateway: StoreGateway,
    /// Whether the store has independent WAL readers; a memory store has
    /// none, so its snapshots run on the writer.
    pooled: bool,
}

/// A cheap, cloneable way to run inbox work on a running
/// [`InboxGatewayOwner`].
#[derive(Debug, Clone)]
pub struct InboxGateway {
    handle: GatewayHandle,
    /// Whether the store has independent WAL readers; see
    /// [`InboxGatewayOwner`].
    pooled: bool,
}

/// A bound source for finite synchronous projections, decided once from
/// whether the store has independent WAL readers.
#[derive(Debug, Clone)]
pub struct InboxSnapshotSource {
    backend: Arc<SnapshotBackend>,
}

#[derive(Debug)]
enum SnapshotBackend {
    Writer(GatewayHandle),
    /// A memory store: projections run on the writer under `query_only`.
    WriterOnly(GatewayHandle),
}

impl InboxSnapshotSource {
    /// Run one finite projection on a snapshot: an independent WAL reader
    /// when the store has one, otherwise the writer under `query_only`.
    pub fn project<R, E, F>(&self, project: F) -> Result<Result<R, E>, GatewayError>
    where
        F: for<'s> FnOnce(&SnapshotInbox<'s>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        match self.backend.as_ref() {
            SnapshotBackend::Writer(handle) => {
                handle.project_pooled(|read| project_on(read, project))?
            }
            SnapshotBackend::WriterOnly(handle) => {
                handle.exclusive_blocking(|store| project_read_only_on(store, project))?
            }
        }
    }
}

impl InboxGatewayOwner {
    /// Ensure the inbox tables on `store`, then start the store gateway on
    /// it. Blocks on SQLite, as [`Inbox::new`] and [`StoreGateway::start`]
    /// do: call it where blocking is allowed.
    pub fn start(store: EventStore, config: GatewayConfig) -> Result<Self, InboxGatewayStartError> {
        Inbox::ensure_tables(store.connection())?;
        let pooled = store.read_pool().map_err(GatewayError::from)?.is_some();
        Ok(Self {
            gateway: StoreGateway::start(store, config)?,
            pooled,
        })
    }

    pub fn handle(&self) -> InboxGateway {
        InboxGateway {
            handle: self.gateway.handle(),
            pooled: self.pooled,
        }
    }

    /// Stop admitting work, let the queued work finish, and hand the store
    /// back. See [`StoreGateway::close`].
    pub async fn close(self) -> Result<EventStore, GatewayError> {
        self.gateway.close().await
    }
}

impl InboxGateway {
    /// Reader checkouts under the gateway's admission; see
    /// [`GatewayHandle::admitted_readers`]. `None` for a memory store.
    pub fn admitted_readers(&self) -> Option<gateway::AdmittedReaders> {
        self.handle.admitted_readers()
    }

    /// Run `work` alone on the writer thread with the inbox. Inbox methods
    /// open and commit their own transactions, under the durability each
    /// one requires. [`Inbox::store_mut`] reaches the other writers that
    /// share a Session's aggregate. A transaction `work` leaves open is
    /// rolled back and answered with [`GatewayError::LeftOpen`].
    pub async fn exclusive<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: for<'s> FnOnce(&mut LentInbox<'s>) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.handle
            .exclusive(|store| work(&mut Inbox::lent(store)))
            .await
    }

    /// Run exclusive work for a synchronous port that must return its
    /// answer before yielding to the runtime.
    pub fn exclusive_blocking<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: for<'s> FnOnce(&mut LentInbox<'s>) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.handle
            .exclusive_blocking(|store| work(&mut Inbox::lent(store)))
    }

    /// Empty the WAL after a deletion; see
    /// [`GatewayHandle::scrub_wal_blocking`].
    pub fn scrub_wal_blocking(&self, wait: std::time::Duration) -> bool {
        self.handle.scrub_wal_blocking(wait)
    }

    /// Jobs waiting for the writer now.
    pub fn queued(&self) -> usize {
        self.handle.queued()
    }

    /// Bind projections to this store before the first synchronous read.
    pub fn snapshot_source(&self) -> Result<InboxSnapshotSource, GatewayError> {
        let handle = self.handle.clone();
        let backend = if self.pooled {
            SnapshotBackend::Writer(handle)
        } else {
            SnapshotBackend::WriterOnly(handle)
        };
        Ok(InboxSnapshotSource {
            backend: Arc::new(backend),
        })
    }

    /// Run `work` against an independent WAL snapshot. See
    /// [`GatewayHandle::read`]. `work` reaches only the inbox's reads: no
    /// store, connection or mutation, so it cannot write even when a memory
    /// store serves it on the writer connection.
    pub async fn read<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: for<'s> FnOnce(&ReadInbox<'s>) -> R + Send + 'static,
        R: grapt_store::read_pool::ReadOutcome + Send + 'static,
    {
        self.handle
            .read(|store| work(&Inbox::read_only(store)))
            .await
    }

    /// Run `work` against the store itself, for readers outside the inbox
    /// such as Session lookups. A file store serves it on an independent
    /// reader opened read-only, never the writer's connection; only an
    /// anonymous memory store, which has no other connection, serves it on
    /// the writer under the exclusive cleanup.
    pub async fn read_store<F, R>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&EventStore) -> R + Send + 'static,
        R: grapt_store::read_pool::ReadOutcome + Send + 'static,
    {
        self.handle.read(|store| work(store)).await
    }

    /// Commit `work` with [`Durability::Full`], for the inbox's `_within`
    /// functions. See [`GatewayHandle::write`].
    pub async fn write_full<R, E, F>(&self, work: F) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        self.write(Durability::Full, work).await
    }

    /// Commit `work` with [`Durability::Normal`]: streaming content only;
    /// the store refuses an intent written here.
    pub async fn write_normal<R, E, F>(&self, work: F) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        self.write(Durability::Normal, work).await
    }

    async fn write<R, E, F>(
        &self,
        durability: Durability,
        work: F,
    ) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        self.handle.write(durability, work).await
    }
}

fn project_on<R, E>(
    mut read: ReadLease,
    project: impl FnOnce(&SnapshotInbox<'_>) -> Result<R, E>,
) -> Result<Result<R, E>, GatewayError> {
    let result = project(&Inbox::lent(read.store_mut()));
    if result.is_ok() {
        read.finish()?;
    } else {
        // A failed projection cannot prove its reader is safe to reuse.
        read.discard();
    }
    Ok(result)
}

/// Project on the writer's own store with writes refused by the database.
fn project_read_only_on<R, E>(
    store: &mut EventStore,
    project: impl FnOnce(&SnapshotInbox<'_>) -> Result<R, E>,
) -> Result<Result<R, E>, GatewayError> {
    let inbox = Inbox::lent(store);
    gateway::project_read_only(inbox.store(), || project(&inbox))
}
