//! Async access to the inbox through the store gateway. The writer thread
//! of [`StoreGateway`] owns the store. Each job borrows it as an
//! [`Inbox`], so no inbox mutex or store borrow is ever held on an async
//! task. Reads run on pooled WAL snapshots.
use crate::admission::{Inbox, InboxError, ReadOnlyStore};
use grapt_store::gateway::{
    self, Committed, Durability, GatewayConfig, GatewayError, GatewayHandle, StoreGateway,
    WriteFailure,
};
use grapt_store::read_pool::{ReadLease, ReadPool};
use grapt_store::{EventStore, GovernedTransaction};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The inbox as the writer thread lends it to one job.
pub type LentInbox<'s> = Inbox<&'s mut EventStore>;

/// The inbox a read sees: its reads only, never its store.
pub type ReadInbox<'s> = Inbox<ReadOnlyStore<'s>>;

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
}

/// A cheap, cloneable way to run inbox work on a running
/// [`InboxGatewayOwner`].
#[derive(Debug, Clone)]
pub struct InboxGateway {
    backend: Backend,
}

#[derive(Debug, Clone)]
enum Backend {
    Writer(GatewayHandle),
    /// Strangler-transitional; see [`InboxGateway::shared`].
    Shared(Shared),
}

#[derive(Debug, Clone)]
struct Shared {
    inbox: Arc<Mutex<Inbox>>,
    /// One read bound for every clone; each read asks the current store for
    /// its pool, so a replaced store is read, never a stale one.
    reads: gateway::PooledReads,
}

/// A bound source for finite synchronous projections. File-backed shared
/// stores capture the pool before planning, so projections never wait on
/// the writer mutex just to reach an independent reader.
#[derive(Debug, Clone)]
pub struct InboxSnapshotSource {
    backend: Arc<SnapshotBackend>,
}

#[derive(Debug)]
enum SnapshotBackend {
    Writer(GatewayHandle),
    Pool(ReadPool),
    SharedMemory(Arc<Mutex<Inbox>>),
}

impl InboxSnapshotSource {
    pub fn project<R, E>(
        &self,
        project: impl FnOnce(&Inbox) -> Result<R, E>,
    ) -> Result<Result<R, E>, GatewayError> {
        match self.backend.as_ref() {
            SnapshotBackend::Writer(handle) => {
                handle.project_pooled(|read| project_on(read, project))?
            }
            SnapshotBackend::Pool(pool) => project_on(pool.checkout()?, project),
            SnapshotBackend::SharedMemory(inbox) => {
                let inbox = lock(inbox);
                gateway::project_read_only(inbox.store(), || project(&inbox))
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
        Ok(Self {
            gateway: StoreGateway::start(store, config)?,
        })
    }

    pub fn handle(&self) -> InboxGateway {
        InboxGateway {
            backend: Backend::Writer(self.gateway.handle()),
        }
    }

    /// Stop admitting work, let the queued work finish, and hand the store
    /// back. See [`StoreGateway::close`].
    pub async fn close(self) -> Result<EventStore, GatewayError> {
        self.gateway.close().await
    }
}

impl InboxGateway {
    /// Strangler-transitional: run inbox work under an existing shared
    /// `Mutex<Inbox>`, so callers can move to this interface before the
    /// writer thread owns the store. Each call holds the lock only while its
    /// work runs and never across an `.await`, but it does block the calling
    /// thread for that long. Work runs under the writer thread's own
    /// witness, panic handling and cleanup, so it answers as it would there.
    /// Removed when the store moves to the writer thread.
    pub fn shared(inbox: Arc<Mutex<Inbox>>) -> Self {
        Self {
            backend: Backend::Shared(Shared {
                inbox,
                reads: gateway::PooledReads::new(),
            }),
        }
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
        match &self.backend {
            Backend::Writer(handle) => {
                handle
                    .exclusive(|store| work(&mut Inbox::lent(store)))
                    .await
            }
            Backend::Shared(Shared { inbox, .. }) => exclusive_shared(inbox, work),
        }
    }

    /// Run exclusive work for a synchronous port that must return its
    /// answer before yielding to the runtime.
    pub fn exclusive_blocking<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: for<'s> FnOnce(&mut LentInbox<'s>) -> R + Send + 'static,
        R: Send + 'static,
    {
        match &self.backend {
            Backend::Writer(handle) => {
                handle.exclusive_blocking(|store| work(&mut Inbox::lent(store)))
            }
            Backend::Shared(Shared { inbox, .. }) => exclusive_shared(inbox, work),
        }
    }

    /// Bind projections to this store before the first synchronous read.
    pub fn snapshot_source(&self) -> Result<InboxSnapshotSource, GatewayError> {
        let backend = match &self.backend {
            Backend::Writer(handle) => SnapshotBackend::Writer(handle.clone()),
            Backend::Shared(Shared { inbox, .. }) => match lock(inbox).store().read_pool()? {
                Some(pool) => SnapshotBackend::Pool(pool),
                None => SnapshotBackend::SharedMemory(inbox.clone()),
            },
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
        R: Send + 'static,
    {
        match &self.backend {
            Backend::Writer(handle) => handle.read(|store| work(&Inbox::read_only(store))).await,
            // Reads share the writer's connection here, so they get the
            // exclusive cleanup too.
            Backend::Shared(Shared { inbox, .. }) => {
                gateway::exclusive_on(lock(inbox).store_mut(), |store| {
                    work(&Inbox::read_only(store))
                })
            }
        }
    }

    /// Run `work` against the store itself, for readers outside the inbox
    /// such as Session lookups. A file store serves it on an independent
    /// reader opened read-only, never the writer's connection; only an
    /// anonymous memory store, which has no other connection, serves it on
    /// the writer under the exclusive cleanup.
    pub async fn read_store<F, R>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&EventStore) -> R + Send + 'static,
        R: Send + 'static,
    {
        match &self.backend {
            Backend::Writer(handle) => handle.read(|store| work(store)).await,
            Backend::Shared(shared) => {
                // One guard decides and, for a memory store, reads, so no
                // store swap lands in between. A file read takes only the pool
                // handle under it; waiting for a free reader never holds the
                // inbox.
                let pool = {
                    let mut inbox = lock(&shared.inbox);
                    match inbox.store().read_pool()? {
                        Some(pool) => pool,
                        None => {
                            return gateway::exclusive_on(inbox.store_mut(), |store| work(store))
                        }
                    }
                };
                shared.reads.read(pool, |store| work(store)).await
            }
        }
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
        match &self.backend {
            Backend::Writer(handle) => handle.write(durability, work).await,
            Backend::Shared(Shared { inbox, .. }) => {
                gateway::write_on(lock(inbox).store_mut(), durability, work)
            }
        }
    }
}

fn project_on<R, E>(
    read: ReadLease,
    project: impl FnOnce(&Inbox) -> Result<R, E>,
) -> Result<Result<R, E>, GatewayError> {
    let inbox = Inbox::from_read(read);
    let result = project(&inbox);
    if result.is_ok() {
        inbox.finish_read()?;
    } else {
        inbox.discard_read();
    }
    Ok(result)
}

fn exclusive_shared<R>(
    inbox: &Mutex<Inbox>,
    work: impl FnOnce(&mut LentInbox<'_>) -> R,
) -> Result<R, GatewayError> {
    gateway::exclusive_on(lock(inbox).store_mut(), |store| {
        work(&mut Inbox::lent(store))
    })
}

/// A poisoned lock means a panic in work that held it outside this gateway;
/// the gateway's own work cannot poison it, since every call catches its
/// panic. Each call returns the connection to autocommit before its work
/// runs, so recovering the guard never hands a leaked transaction on.
fn lock(inbox: &Mutex<Inbox>) -> MutexGuard<'_, Inbox> {
    inbox.lock().unwrap_or_else(PoisonError::into_inner)
}
