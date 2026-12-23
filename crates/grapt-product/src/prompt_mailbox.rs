//! Bounded prompt mailbox and capacity reservations, layered below
//! `application`, `prompt_submission`, and `prompt_driver`.
use grapt_types::ExecutionId;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

use crate::execution_types::StopReason;

pub(crate) type Work = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
pub(crate) type Cancel = Arc<dyn Fn() + Send + Sync>;
pub(crate) type Shutdown = Arc<dyn Fn(StopReason) + Send + Sync>;
pub(crate) type Admission = Arc<Mutex<Option<StopReason>>>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PromptAdmissionError {
    #[error("prompt execution capacity is unavailable")]
    ExecutionCapacity(#[source] tokio::sync::TryAcquireError),
    #[error("prompt execution owner is unavailable")]
    ExecutionOwner(#[source] mpsc::error::TrySendError<()>),
    #[error("Session stop capacity is unavailable; retry after another stop completes")]
    StopCapacity(#[source] tokio::sync::TryAcquireError),
    #[error("Session stop owner is unavailable; restart the service")]
    StopOwner(#[source] mpsc::error::TrySendError<()>),
}

impl From<PromptAdmissionError> for String {
    fn from(error: PromptAdmissionError) -> Self {
        error.to_string()
    }
}

pub(crate) struct Job {
    pub(crate) execution: Option<ExecutionId>,
    pub(crate) work: Work,
    pub(crate) cancel: Shutdown,
    pub(crate) failed: Cancel,
    pub(crate) capacity: OwnedSemaphorePermit,
}

pub(crate) struct ChannelParts {
    pub(crate) receiver: mpsc::Receiver<Job>,
    pub(crate) admission: Admission,
    pub(crate) capacity: Arc<Semaphore>,
    pub(crate) spawn_custody: Arc<crate::subagent_lifecycle::SpawnCustody>,
}

#[derive(Clone)]
pub(crate) struct PromptMailbox {
    sender: mpsc::Sender<Job>,
    capacity: Arc<Semaphore>,
    controls: Arc<Semaphore>,
    admission: Admission,
    pub(crate) spawn_custody: Arc<crate::subagent_lifecycle::SpawnCustody>,
}

pub(crate) struct Reservation {
    permit: mpsc::OwnedPermit<Job>,
    capacity: OwnedSemaphorePermit,
    admission: Admission,
}

impl PromptMailbox {
    pub(crate) fn channel() -> (Self, ChannelParts) {
        let (sender, receiver) =
            mpsc::channel(2 * grapt_engine::wake_custody::MAX_ACTIVE_EXECUTIONS);
        let capacity = Arc::new(Semaphore::new(
            grapt_engine::wake_custody::MAX_ACTIVE_EXECUTIONS,
        ));
        let admission = Arc::new(Mutex::new(None));
        let spawn_custody = Arc::new(crate::subagent_lifecycle::SpawnCustody::new());
        (
            Self {
                sender,
                capacity: Arc::clone(&capacity),
                controls: Arc::new(Semaphore::new(
                    grapt_engine::wake_custody::MAX_ACTIVE_EXECUTIONS,
                )),
                admission: Arc::clone(&admission),
                spawn_custody: Arc::clone(&spawn_custody),
            },
            ChannelParts {
                receiver,
                admission,
                capacity,
                spawn_custody,
            },
        )
    }

    /// Reserve before durable admission. The permit covers queued AND running
    /// executions and remains held until the owned future has ended.
    pub(crate) fn reserve(&self) -> Result<Reservation, PromptAdmissionError> {
        let capacity = Arc::clone(&self.capacity)
            .try_acquire_owned()
            .map_err(PromptAdmissionError::ExecutionCapacity)?;
        let permit = self
            .sender
            .clone()
            .try_reserve_owned()
            .map_err(|error| PromptAdmissionError::ExecutionOwner(reservation_error(error)))?;
        Ok(Reservation {
            permit,
            capacity,
            admission: Arc::clone(&self.admission),
        })
    }

    /// Whether shutdown has closed admission: work reserved now never runs.
    /// An unreadable lock counts as closed, so callers stop asking.
    pub(crate) fn closing(&self) -> bool {
        self.admission
            .lock()
            .map_or(true, |closed| closed.is_some())
    }

    /// Control work remains available even when all prompt slots are occupied.
    pub(crate) fn reserve_control(&self) -> Result<Reservation, PromptAdmissionError> {
        let capacity = Arc::clone(&self.controls)
            .try_acquire_owned()
            .map_err(PromptAdmissionError::StopCapacity)?;
        let permit = self
            .sender
            .clone()
            .try_reserve_owned()
            .map_err(|error| PromptAdmissionError::StopOwner(reservation_error(error)))?;
        Ok(Reservation {
            permit,
            capacity,
            admission: Arc::clone(&self.admission),
        })
    }
}

fn reservation_error<T>(error: mpsc::error::TrySendError<T>) -> mpsc::error::TrySendError<()> {
    match error {
        mpsc::error::TrySendError::Full(_) => mpsc::error::TrySendError::Full(()),
        mpsc::error::TrySendError::Closed(_) => mpsc::error::TrySendError::Closed(()),
    }
}

impl Reservation {
    #[cfg(test)]
    pub(crate) fn submit(self, execution: ExecutionId, work: Work, cancel: Cancel, failed: Cancel) {
        self.submit_shutdown(execution, work, Arc::new(move |_| cancel()), failed);
    }

    pub(crate) fn submit_shutdown(
        self,
        execution: ExecutionId,
        work: Work,
        cancel: Shutdown,
        failed: Cancel,
    ) {
        Self::submit_job(
            self.permit,
            &self.admission,
            Job {
                execution: Some(execution),
                work,
                cancel,
                failed,
                capacity: self.capacity,
            },
        );
    }

    pub(crate) fn submit_control(self, work: Work) {
        Self::submit_job(
            self.permit,
            &self.admission,
            Job {
                execution: None,
                work,
                cancel: Arc::new(|_| {}),
                failed: Arc::new(|| {}),
                capacity: self.capacity,
            },
        );
    }

    fn submit_job(permit: mpsc::OwnedPermit<Job>, admission: &Admission, job: Job) {
        let held = match admission.lock() {
            Ok(held) => held,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(reason) = *held {
            drop(held);
            (job.cancel)(reason);
            // Dropping control work closes its reply instead of enqueuing
            // through a permit that outlived the driver's final drain.
            drop(job);
        } else {
            permit.send(job);
        }
    }
}
