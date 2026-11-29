//! Async access to the inbox through the store gateway. The writer thread
//! of [`StoreGateway`] owns the store. Each job borrows it as an
//! [`Inbox`], so no inbox mutex or store borrow is ever held on an async
//! task. Reads run on pooled WAL snapshots.
use crate::admission::{Inbox, InboxError, ReadOnlyStore};
use grapt_store::gateway::{
    Committed, Durability, GatewayConfig, GatewayError, GatewayHandle, StoreGateway, WriteFailure,
};
use grapt_store::{EventStore, GovernedTransaction};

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
    handle: GatewayHandle,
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
            handle: self.gateway.handle(),
        }
    }

    /// Stop admitting work, let the queued work finish, and hand the store
    /// back. See [`StoreGateway::close`].
    pub async fn close(self) -> Result<EventStore, GatewayError> {
        self.gateway.close().await
    }
}

impl InboxGateway {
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

    /// Run `work` against an independent WAL snapshot. See
    /// [`GatewayHandle::read`]. `work` reaches only the inbox's reads: no
    /// store, connection or mutation, so it cannot write even when a memory
    /// store serves it on the writer connection.
    pub async fn read<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: for<'s> FnOnce(&ReadInbox<'s>) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.handle
            .read(|store| work(&Inbox::read_only(store)))
            .await
    }

    /// Commit `work` with [`Durability::Full`], for the inbox's `_within`
    /// functions. See [`GatewayHandle::write`].
    pub async fn write_full<R, E, F>(&self, work: F) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        self.handle.write(Durability::Full, work).await
    }

    /// Commit `work` with [`Durability::Normal`]: streaming content only;
    /// the store refuses an intent written here.
    pub async fn write_normal<R, E, F>(&self, work: F) -> Result<Committed<R>, WriteFailure<E>>
    where
        F: FnOnce(&GovernedTransaction<'_>) -> Result<R, E> + Send + 'static,
        R: Send + 'static,
        E: Send + 'static,
    {
        self.handle.write(Durability::Normal, work).await
    }
}
