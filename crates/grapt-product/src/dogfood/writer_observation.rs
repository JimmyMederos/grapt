//! Admit deadline-bound observations of the inbox writer for waiting tools.
use grapt_runtime::ToolCancellation;
use grapt_session::inbox::{InboxGateway, LentInbox};
use grapt_types::InterruptionSource;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::{sync::Semaphore, time::Instant};

#[derive(Clone)]
pub(super) struct WriterObservations(Arc<Semaphore>);

impl WriterObservations {
    pub(super) fn new() -> Self {
        // The transitional gateway takes a blocking mutex. Only one observer
        // per application can queue there, even if its caller already left.
        Self(Arc::new(Semaphore::new(1)))
    }

    pub(super) async fn observe<T: Send + 'static, E>(
        &self,
        gateway: &InboxGateway,
        limit: &ObservationLimit,
        work: impl FnOnce(&mut LentInbox<'_>, &dyn Fn() -> bool) -> Result<T, E> + Send + 'static,
    ) -> Result<Observation<T>, E>
    where
        E: std::error::Error + Send + 'static + From<WriterObservationError>,
    {
        let admission = Arc::new(ObservationAdmission::default());
        let worker = Arc::clone(&admission);
        let gateway = gateway.clone();
        let worker_limit = limit.clone();
        let job = async {
            let permit = Arc::clone(&self.0)
                .acquire_owned()
                .await
                .map_err(WriterObservationError::Admission)?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                gateway.exclusive_blocking(move |inbox| {
                    if worker.entered.swap(true, Ordering::AcqRel) {
                        return Ok(None);
                    }
                    if let Some(stop) = worker_limit.reached() {
                        return Ok(Some(Observation::Stopped(stop)));
                    }
                    let cancelled = || {
                        worker.cancelled.load(Ordering::Acquire) || worker_limit.reached().is_some()
                    };
                    work(inbox, &cancelled).map(Observation::Ready).map(Some)
                })
            })
            .await
            .map_err(WriterObservationError::Task)?
            .map_err(WriterObservationError::Gateway)?
        };
        tokio::pin!(job);
        let pending = Pending(admission);
        let stop = tokio::select! {
            biased;
            stop = limit.wait() => stop,
            result = &mut job => return result?.ok_or_else(|| E::from(WriterObservationError::Abandoned)),
        };
        if pending.cancel() {
            // An admitted callback may reconcile mail. Join it before
            // reporting the stop so it cannot write after the wait returns.
            job.await?;
        }
        Ok(Observation::Stopped(stop))
    }
}

#[derive(Default)]
struct ObservationAdmission {
    entered: AtomicBool,
    cancelled: AtomicBool,
}

struct Pending(Arc<ObservationAdmission>);

impl Pending {
    fn cancel(&self) -> bool {
        self.0.cancelled.store(true, Ordering::Release);
        self.0.entered.swap(true, Ordering::AcqRel)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) enum Observation<T> {
    Ready(T),
    Stopped(Stop),
}

pub(super) enum Stop {
    Deadline,
    Cancelled(Option<InterruptionSource>),
}

#[derive(Clone)]
pub(super) struct ObservationLimit {
    deadline: Instant,
    cancellation: ToolCancellation,
}

impl ObservationLimit {
    pub(super) fn new(deadline: Instant, cancellation: &ToolCancellation) -> Self {
        Self {
            deadline,
            cancellation: cancellation.clone(),
        }
    }

    fn reached(&self) -> Option<Stop> {
        if let Some(source) = self.cancellation.cancelled_by() {
            Some(Stop::Cancelled(Some(source)))
        } else {
            (Instant::now() >= self.deadline).then_some(Stop::Deadline)
        }
    }

    pub(super) async fn wait(&self) -> Stop {
        if let Some(stop) = self.reached() {
            return stop;
        }
        let mut cancellation = self.cancellation.clone();
        tokio::select! {
            biased;
            source = cancellation.changed() => Stop::Cancelled(source),
            _ = tokio::time::sleep_until(self.deadline) => Stop::Deadline,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum WriterObservationError {
    #[error("{0}")]
    Admission(#[source] tokio::sync::AcquireError),
    #[error("inbox observation task failed: {0}")]
    Task(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Gateway(#[source] grapt_store::gateway::GatewayError),
    #[error("inbox observation was abandoned")]
    Abandoned,
}
