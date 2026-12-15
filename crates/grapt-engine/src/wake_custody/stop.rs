use std::sync::Arc;

use grapt_types::{ExecutionId, SessionId};
use tokio::sync::{watch, OwnedSemaphorePermit};

use super::{
    Slot, StopReceiptError, WakeError, WakeReservation, WakeSlots, DRAIN_BOUND, PER_SESSION,
};

#[derive(Debug)]
pub(super) struct StopFlight {
    pub(super) receipt: StopReceipt,
    pub(super) execution: Option<ExecutionId>,
    pub(super) processes: bool,
    pub(super) resume_pending: bool,
}

/// Keeps admission closed until every admitted owner and its cleanup have ended.
#[derive(Debug)]
pub struct StopReservation {
    pub(super) slot: Arc<Slot>,
    pub(super) completed: watch::Sender<Option<Result<(), Arc<StopReceiptError>>>>,
    pub(super) released: bool,
    pub(super) outcome: Option<Result<(), Arc<StopReceiptError>>>,
}

#[derive(Debug)]
pub enum StopAdmission<T> {
    Owner(StopReservation, T),
    Joined(StopReceipt),
}

#[derive(Debug)]
pub enum StopRelease {
    ProcessesRequested,
    Released(Option<WakeReservation>),
}

#[derive(Debug, Clone)]
pub struct StopReceipt {
    pub(super) completed: watch::Receiver<Option<Result<(), Arc<StopReceiptError>>>>,
}

impl StopReceipt {
    pub async fn wait(mut self) -> Result<(), Arc<StopReceiptError>> {
        loop {
            if let Some(result) = self.completed.borrow().clone() {
                return result;
            }
            self.completed
                .changed()
                .await
                .map_err(|error| Arc::new(StopReceiptError::Closed(error)))?;
        }
    }
}

impl StopReservation {
    pub fn receipt(&self) -> StopReceipt {
        StopReceipt {
            completed: self.completed.subscribe(),
        }
    }

    pub fn processes_requested(&self) -> bool {
        self.slot
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stop
            .as_ref()
            .is_some_and(|flight| flight.processes)
    }

    /// Close receipt eligibility at the same boundary as reopening admission.
    /// A join's cleanup and resume intents belong to this driver until release.
    pub fn release_admission(
        &mut self,
        processes_stopped: bool,
        resume: Option<&SessionId>,
    ) -> Result<StopRelease, WakeError> {
        let mut state = self.slot.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.stop.as_ref().is_some_and(|flight| flight.processes) && !processes_stopped {
            return Ok(StopRelease::ProcessesRequested);
        }
        let resume = resume.filter(|_| {
            state
                .stop
                .as_ref()
                .is_some_and(|flight| flight.resume_pending)
        });
        // A later stop must find and cancel this wake even if scheduling it
        // pauses after admission reopens.
        let wake = resume
            .map(|session| WakeSlots::reservation(session, Arc::clone(&self.slot), &mut state))
            .transpose()?;
        state.stop = None;
        state.stopping = false;
        self.released = true;
        Ok(StopRelease::Released(wake))
    }

    pub fn finish(mut self, result: Result<(), StopReceiptError>) {
        self.outcome = Some(result.map_err(Arc::new));
    }

    pub async fn drained(&self) -> Result<OwnedSemaphorePermit, WakeError> {
        // Wait for owner lifecycle, not running permits. A parked or cancelled
        // owner holds no running permit, so the semaphore can be fully free
        // while such an owner (or its retained completion handle) is alive.
        // Reporting drained then would reopen admission and receipt the stop
        // before that cleanup settles.
        let deadline = tokio::time::Instant::now() + DRAIN_BOUND;
        let settled = async {
            loop {
                // Register the wake-up before reading the count: `notify_waiters`
                // only wakes waiters that are already registered, so an owner
                // dropping between the read and the await would otherwise be lost.
                let notified = self.slot.owners_settled.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.slot.live_owners() == 0 {
                    break;
                }
                notified.await;
            }
        };
        tokio::time::timeout_at(deadline, settled)
            .await
            .map_err(WakeError::DrainTimeout)?;
        // Admission reopens holding every running permit, so no owner can start
        // between this drain and the release of admission.
        tokio::time::timeout_at(
            deadline,
            Arc::clone(&self.slot.capacity).acquire_many_owned(PER_SESSION as u32),
        )
        .await
        .map_err(WakeError::DrainTimeout)?
        .map_err(WakeError::DrainUnavailable)
    }
}

impl Drop for StopReservation {
    fn drop(&mut self) {
        if !self.released {
            let mut state = self.slot.state.lock().unwrap_or_else(|p| p.into_inner());
            state.stopping = false;
            state.stop = None;
        }
        self.completed.send_replace(Some(
            self.outcome
                .take()
                .unwrap_or_else(|| Err(Arc::new(StopReceiptError::Dropped))),
        ));
    }
}
