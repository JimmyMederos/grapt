//! Reads on independent WAL snapshots, admitted under a bound before they
//! reach Tokio's blocking pool. A read whose caller stopped waiting, or that
//! reaches its turn after the gateway began closing, never runs: that is
//! checked before it waits for a reader and again once it holds one.
//! Closing waits for every admitted read, so none runs after `close` returns.
use super::{Admission, GatewayError};
use crate::read_pool::{ReadLease, ReadOutcome, ReadPool, ReadPoolError, READ_WAIT};
use crate::EventStore;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

#[derive(Debug, Clone)]
pub(super) struct Readers {
    pool: ReadPool,
    bound: ReadBound,
}

/// The admission bound and closing flag reads pass, apart from the pool they
/// read from.
#[derive(Debug, Clone)]
struct ReadBound {
    permits: Arc<Semaphore>,
    admitted: u32,
    admission: Arc<Admission>,
}

/// Why a read stops before its callback.
enum Skip {
    Abandoned,
    Closed,
}

impl Readers {
    pub(super) fn new(
        pool: ReadPool,
        admitted: usize,
        admission: Arc<Admission>,
    ) -> Result<Self, GatewayError> {
        Ok(Self {
            pool,
            bound: ReadBound::new(admitted, admission)?,
        })
    }

    pub(super) fn pool(&self) -> &ReadPool {
        &self.pool
    }

    pub(super) fn project<R>(&self, work: impl FnOnce(ReadLease) -> R) -> Result<R, GatewayError> {
        // The callback holds its own reference: admission stays taken until
        // it returns, even after it drops the lease.
        let permit = Arc::new(self.bound.admit()?);
        Ok(work(self.lease(Arc::clone(&permit), || READ_WAIT)?))
    }

    /// A reader held under `permit`, so `close` waits until it is returned.
    fn lease(
        &self,
        permit: Arc<OwnedSemaphorePermit>,
        remaining: impl Fn() -> Duration,
    ) -> Result<ReadLease, ReadPoolError> {
        let lease = self.pool.checkout_within(remaining)?.hold_admission(permit);
        if self.bound.admission.closing() {
            // No work ran on it; return the capacity, not the connection.
            lease.discard();
            return Err(ReadPoolError::Closed);
        }
        Ok(lease)
    }

    pub(super) async fn fence(&self) {
        self.bound.fence().await;
    }

    pub(super) async fn read<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: ReadOutcome + Send + 'static,
    {
        self.bound.read(self.pool.clone(), work).await
    }
}

/// Reader checkouts that pass the gateway's admission.
///
/// The raw [`ReadPool`] knows nothing of the gateway, so a lease from it can
/// start after [`super::StoreGateway::close`] has returned. These take an
/// admission permit first: none is lent once closing begins, and `close`
/// waits until every lease lent before that has been finished or dropped.
#[derive(Debug, Clone)]
pub struct AdmittedReaders(Readers);

impl AdmittedReaders {
    pub(super) fn new(readers: Readers) -> Self {
        Self(readers)
    }

    pub fn checkout(&self) -> Result<ReadLease, ReadPoolError> {
        self.checkout_within(|| READ_WAIT)
    }

    /// See [`ReadPool::checkout_within`]. A full admission is
    /// [`ReadPoolError::Busy`]; a closing gateway is [`ReadPoolError::Closed`].
    pub fn checkout_within(
        &self,
        remaining: impl Fn() -> Duration,
    ) -> Result<ReadLease, ReadPoolError> {
        let permit = self.0.bound.admit().map_err(|error| match error {
            GatewayError::Closed => ReadPoolError::Closed,
            GatewayError::StorageStalled
            | GatewayError::Busy
            | GatewayError::WriterReentry
            | GatewayError::Panicked
            | GatewayError::ExclusivePanicked
            | GatewayError::LeftOpen
            | GatewayError::OutcomeUnknown
            | GatewayError::Storage(_)
            | GatewayError::SqliteStorage(_)
            | GatewayError::WriterStopped(_)
            | GatewayError::Close(_)
            | GatewayError::Read(_)
            | GatewayError::Start(_) => ReadPoolError::Busy,
        })?;
        self.0.lease(Arc::new(permit), remaining)
    }
}

impl ReadBound {
    fn new(admitted: usize, admission: Arc<Admission>) -> Result<Self, GatewayError> {
        let admitted = u32::try_from(admitted)
            .ok()
            .filter(|admitted| (*admitted as usize) <= Semaphore::MAX_PERMITS)
            .ok_or_else(|| GatewayError::Start("the read bound is too large".into()))?;
        Ok(Self {
            permits: Arc::new(Semaphore::new(admitted as usize)),
            admitted,
            admission,
        })
    }

    /// Wait until every admitted read has finished or been skipped, then
    /// close the bound for good. Called after admission closed, so no read
    /// can take a permit while this waits.
    async fn fence(&self) {
        // The semaphore is closed only below, so this only waits.
        let _all = self.permits.acquire_many(self.admitted).await;
        self.permits.close();
    }

    fn admit(&self) -> Result<OwnedSemaphorePermit, GatewayError> {
        self.admission
            .admit((), |()| {
                Arc::clone(&self.permits)
                    .try_acquire_owned()
                    .map_err(|_| (GatewayError::StorageStalled, ()))
            })
            .map_err(|(error, ())| error)
    }

    async fn read<R, F>(&self, pool: ReadPool, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: ReadOutcome + Send + 'static,
    {
        let permit = self.admit()?;
        let (reply, answer) = oneshot::channel();
        let admission = Arc::clone(&self.admission);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let skip = || {
                if reply.is_closed() {
                    Some(Skip::Abandoned)
                } else if admission.closing() {
                    Some(Skip::Closed)
                } else {
                    None
                }
            };
            // Before the checkout, so a skipped read never waits for a reader.
            let read = match skip() {
                Some(skip) => Err(skip),
                None => (|| {
                    let mut lease = match pool.checkout() {
                        Ok(lease) => lease,
                        Err(error) => return Ok(Err(error.into())),
                    };
                    // Again with the reader in hand: the checkout may have
                    // waited while the caller left or the gateway closed.
                    if let Some(skip) = skip() {
                        // No work ran on it; return the capacity, not the
                        // connection.
                        lease.discard();
                        return Err(skip);
                    }
                    let value = work(lease.store_mut());
                    if value.failed() {
                        // The read failed: close its reader rather than hand
                        // whatever state the failure left to the next read.
                        lease.discard();
                        return Ok(Ok(value));
                    }
                    Ok(lease.finish().map(|()| value).map_err(GatewayError::from))
                })(),
            };
            match read {
                Err(Skip::Abandoned) => {}
                Err(Skip::Closed) => {
                    let _ = reply.send(Err(GatewayError::Closed));
                }
                Ok(answer) => {
                    let _ = reply.send(answer);
                }
            }
        });
        // The reply drops unsent only when the work unwound.
        answer.await.map_err(|_| GatewayError::Panicked)?
    }
}
