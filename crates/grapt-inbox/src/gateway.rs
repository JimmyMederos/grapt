//! Async access to the inbox through the store gateway. The writer thread
//! of [`StoreGateway`] owns the store. Each job borrows it as an
//! [`Inbox`], so no inbox mutex or store borrow is ever held on an async
//! task. Reads run on pooled WAL snapshots.
use crate::admission::{Inbox, InboxError, ReadOnlyStore};
use grapt_store::gateway::{
    self, Committed, Durability, GatewayConfig, GatewayError, GatewayHandle, StoreGateway,
    WriteFailure,
};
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
    Shared(Arc<Mutex<Inbox>>),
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
            backend: Backend::Shared(inbox),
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
            Backend::Shared(inbox) => gateway::exclusive_on(lock(inbox).store_mut(), |store| {
                work(&mut Inbox::lent(store))
            }),
        }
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
            Backend::Shared(inbox) => gateway::exclusive_on(lock(inbox).store_mut(), |store| {
                work(&Inbox::read_only(store))
            }),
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
            Backend::Shared(inbox) => gateway::write_on(lock(inbox).store_mut(), durability, work),
        }
    }
}

/// A poisoned lock means a panic in work that held it outside this gateway;
/// the gateway's own work cannot poison it, since every call catches its
/// panic. Each call returns the connection to autocommit before its work
/// runs, so recovering the guard never hands a leaked transaction on.
fn lock(inbox: &Mutex<Inbox>) -> MutexGuard<'_, Inbox> {
    inbox.lock().unwrap_or_else(PoisonError::into_inner)
}
