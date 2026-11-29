//! Reads on independent WAL snapshots, admitted under a bound before they
//! reach Tokio's blocking pool. A read whose caller stopped waiting, or that
//! reaches its turn after the gateway began closing, never runs: that is
//! checked before it waits for a reader and again once it holds one.
//! Closing waits for every admitted read, so none runs after `close` returns.
use super::{Admission, GatewayError};
use crate::read_pool::ReadPool;
use crate::EventStore;
use std::sync::Arc;
use tokio::sync::{oneshot, Semaphore};

#[derive(Debug, Clone)]
pub(super) struct Readers {
    pool: ReadPool,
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
        let admitted = u32::try_from(admitted)
            .ok()
            .filter(|admitted| (*admitted as usize) <= Semaphore::MAX_PERMITS)
            .ok_or_else(|| GatewayError::Start("the read bound is too large".into()))?;
        Ok(Self {
            pool,
            permits: Arc::new(Semaphore::new(admitted as usize)),
            admitted,
            admission,
        })
    }

    pub(super) fn pool(&self) -> &ReadPool {
        &self.pool
    }

    /// Wait until every admitted read has finished or been skipped, then
    /// close the bound for good. Called after admission closed, so no read
    /// can take a permit while this waits.
    pub(super) async fn fence(&self) {
        // The semaphore is closed only below, so this only waits.
        let _all = self.permits.acquire_many(self.admitted).await;
        self.permits.close();
    }

    pub(super) async fn read<R, F>(&self, work: F) -> Result<R, GatewayError>
    where
        F: FnOnce(&mut EventStore) -> R + Send + 'static,
        R: Send + 'static,
    {
        let permit = self
            .admission
            .admit((), |()| {
                Arc::clone(&self.permits)
                    .try_acquire_owned()
                    .map_err(|_| (GatewayError::StorageStalled, ()))
            })
            .map_err(|(error, ())| error)?;
        let (reply, answer) = oneshot::channel();
        let pool = self.pool.clone();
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
