//! Serialize principal lifetime while the runtime retains all decisions
//! about promotion, Step boundaries and cancellation of active effects.

mod error;
mod reservation;
mod stop;

pub use error::{
    IdleReservationError, StopAdmissionError, StopFailure, StopIncomplete, StopReceiptError,
    WakeError, WakeHoldError,
};
pub use reservation::{
    CustodyHold, IdleReservation, WakeCompletion, WakeCustody, WakeGuard, WakeReservation,
    WorkspaceIdleReservation,
};
pub use stop::{StopAdmission, StopReceipt, StopRelease, StopReservation};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use grapt_types::{ExecutionId, MessageId, SessionId};
use stop::StopFlight;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

pub const MAX_ACTIVE_EXECUTIONS: usize = 64;

const PER_SESSION: usize = 4;

/// How long a stop waits for admitted owners and their settlement to end.
const DRAIN_BOUND: Duration = Duration::from_secs(15);

/// How many owners may wait on one Session. A parked owner costs no running
/// permit, but its cancellation catalog is still a bounded resource. The
/// global prompt capacity bounds this too: an admitted prompt holds a prompt
/// permit from admission until its work ends, so one Session cannot queue more
/// work than the whole service may run.
const MAX_WAITING: usize = MAX_ACTIVE_EXECUTIONS;

/// At most one wake per durable followup in this process. Claims are bounded
/// by the wakes that hold them, each of which holds a prompt reservation.
#[derive(Debug, Default)]
struct FollowupWakes(Arc<Mutex<HashSet<MessageId>>>);

impl FollowupWakes {
    fn claim(&self, message: &MessageId) -> Option<FollowupWakeClaim> {
        let mut claimed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        claimed.insert(message.clone()).then(|| FollowupWakeClaim {
            claims: Arc::clone(&self.0),
            message: message.clone(),
        })
    }
}

/// The one wake a followup may have; released when dropped.
#[derive(Debug)]
pub struct FollowupWakeClaim {
    claims: Arc<Mutex<HashSet<MessageId>>>,
    message: MessageId,
}

impl Drop for FollowupWakeClaim {
    fn drop(&mut self) {
        self.claims
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.message);
    }
}

#[derive(Debug, Default)]
pub struct WakeSlots(Mutex<HashMap<SlotKey, Weak<Slot>>>, FollowupWakes);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SlotKey {
    Session(SessionId),
    Workspace(PathBuf),
}

pub fn workspace_key(root: &Path) -> Result<PathBuf, WakeError> {
    let root = std::fs::canonicalize(root).map_err(WakeError::WorkspaceRoot)?;
    #[cfg(windows)]
    {
        Ok(PathBuf::from(
            root.to_str()
                .ok_or(WakeError::WorkspaceEncoding)?
                .to_lowercase(),
        ))
    }
    #[cfg(not(windows))]
    {
        Ok(root)
    }
}

#[derive(Debug)]
struct Slot {
    custody: Arc<tokio::sync::Mutex<()>>,
    capacity: Arc<Semaphore>,
    /// Signalled when the last admitted owner ends. A running permit cannot
    /// witness that: a parked owner holds none.
    owners_settled: tokio::sync::Notify,
    /// Signalled when a stop is reserved, so an idle holder can end its work.
    stop_requested: tokio::sync::Notify,
    state: Mutex<SlotState>,
}

#[derive(Debug, Default)]
struct SlotState {
    stopping: bool,
    stop: Option<StopFlight>,
    waiters: Vec<Weak<watch::Sender<bool>>>,
    /// Admitted owners that have not ended: parked, running or settling. Owner
    /// lifecycle accounting, deliberately separate from `capacity`. A parked
    /// owner spends no running permit, so the semaphore alone cannot tell a
    /// stop whether every admitted owner has ended.
    owners: usize,
    /// A rewind or reconcile holds the Session idle: no admission, running
    /// permit, or catalog entry may exist until it ends.
    idle: bool,
}

/// One wake owner's lifecycle, from admission until the last handle retaining
/// it ends. Shared with `completion()`, so retained child and native
/// settlement keeps the owner visible to a stop after the reservation is gone.
#[derive(Debug)]
struct OwnerLife {
    slot: Arc<Slot>,
    released: bool,
}

impl OwnerLife {
    fn release_under_lock(mut self, state: &mut SlotState) {
        self.released = true;
        state.owners = state.owners.saturating_sub(1);
        if state.owners == 0 {
            // This runs under the state lock, so a drain that read the count
            // before this point cannot also miss the notification.
            self.slot.owners_settled.notify_waiters();
        }
    }
}

impl Drop for OwnerLife {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut state = self.slot.state.lock().unwrap_or_else(|p| p.into_inner());
        state.owners = state.owners.saturating_sub(1);
        if state.owners == 0 {
            // This runs under the state lock, so a drain that read the count
            // before this point cannot also miss the notification.
            self.slot.owners_settled.notify_waiters();
        }
    }
}

impl Slot {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn live_owners(&self) -> usize {
        self.lock_state().owners
    }
}

impl WakeSlots {
    /// The one wake a durable queued followup may have in this process.
    pub fn claim_followup(&self, message: &MessageId) -> Option<FollowupWakeClaim> {
        self.1.claim(message)
    }

    fn slot(&self, key: SlotKey) -> Option<Arc<Slot>> {
        let mut slots = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slots.retain(|_, slot| slot.strong_count() > 0);
        Some(match slots.get(&key).and_then(Weak::upgrade) {
            Some(slot) => slot,
            None => {
                if slots.len() >= 2 * MAX_ACTIVE_EXECUTIONS {
                    return None;
                }
                let slot = Arc::new(Slot {
                    custody: Arc::new(tokio::sync::Mutex::new(())),
                    capacity: Arc::new(Semaphore::new(match &key {
                        SlotKey::Session(_) => PER_SESSION,
                        SlotKey::Workspace(_) => MAX_ACTIVE_EXECUTIONS,
                    })),
                    owners_settled: tokio::sync::Notify::new(),
                    stop_requested: tokio::sync::Notify::new(),
                    state: Mutex::new(SlotState::default()),
                });
                slots.insert(key, Arc::downgrade(&slot));
                slot
            }
        })
    }

    /// No active, waiting or newly admitted wake can coexist with this
    /// reservation. Holding the slot itself keeps the Session's identity
    /// stable in the weak catalog. Parking costs no running permit, so the
    /// catalog is what excludes a rewind from a burst of waiting owners.
    pub fn reserve_idle(
        &self,
        session: &SessionId,
    ) -> Result<IdleReservation, IdleReservationError> {
        let slot = self
            .slot(SlotKey::Session(session.clone()))
            .ok_or(IdleReservationError::ServiceCapacity)?;
        let mut state = slot.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.stopping {
            return Err(IdleReservationError::Stopping);
        }
        state.waiters.retain(|waiter| waiter.strong_count() > 0);
        if !state.waiters.is_empty() {
            return Err(IdleReservationError::AdmittedWork);
        }
        let capacity = Arc::clone(&slot.capacity)
            .try_acquire_many_owned(PER_SESSION as u32)
            .map_err(IdleReservationError::Permits)?;
        state.idle = true;
        drop(state);
        Ok(IdleReservation {
            slot,
            capacity: Some(capacity),
            #[cfg(test)]
            after_capacity_release: None,
        })
    }

    pub fn reserve_stop<T, E>(
        &self,
        session: &SessionId,
        processes: bool,
        resume_pending: bool,
        expected: Option<&ExecutionId>,
        interrupt: impl FnOnce() -> Result<(Option<ExecutionId>, T), E>,
    ) -> Result<StopAdmission<T>, StopAdmissionError<E>> {
        let slot = self
            .slot(SlotKey::Session(session.clone()))
            .ok_or(WakeError::SessionCapacity)?;
        let mut state = slot.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(flight) = &mut state.stop {
            if expected.is_some_and(|expected| Some(expected) != flight.execution.as_ref()) {
                return Err(WakeError::ExecutionChanged.into());
            }
            flight.processes |= processes;
            // False omits an intent; it does not veto another caller's request.
            flight.resume_pending |= resume_pending;
            return Ok(StopAdmission::Joined(flight.receipt.clone()));
        }
        let (execution, control) = interrupt().map_err(StopAdmissionError::Interrupt)?;
        let (completed, response) = watch::channel(None);
        state.stopping = true;
        slot.stop_requested.notify_waiters();
        state.stop = Some(StopFlight {
            receipt: StopReceipt {
                completed: response,
            },
            execution,
            processes,
            resume_pending,
        });
        drop(state);
        Ok(StopAdmission::Owner(
            StopReservation {
                slot,
                completed,
                released: false,
                outcome: None,
            },
            control,
        ))
    }

    pub fn reserve(&self, session: &SessionId) -> Result<WakeReservation, WakeError> {
        let slot = self
            .slot(SlotKey::Session(session.clone()))
            .ok_or(WakeError::SessionCapacity)?;
        let mut state = slot.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.stopping {
            return Err(WakeError::PromptDuringStop);
        }
        Self::reservation(session, Arc::clone(&slot), &mut state)
    }

    /// A wake of `session` only while it has none: `None` when another is
    /// running, waiting or settling. Decided under the Session's own lock, so
    /// of several callers one is given it, and a prompt that came first keeps
    /// the Session.
    pub fn reserve_if_idle(
        &self,
        session: &SessionId,
    ) -> Result<Option<WakeReservation>, WakeError> {
        let slot = self
            .slot(SlotKey::Session(session.clone()))
            .ok_or(WakeError::SessionCapacity)?;
        let mut state = slot.lock_state();
        if state.stopping {
            return Err(WakeError::PromptDuringStop);
        }
        state.waiters.retain(|waiter| waiter.strong_count() > 0);
        if !state.waiters.is_empty() || state.owners > 0 {
            return Ok(None);
        }
        Self::reservation(session, Arc::clone(&slot), &mut state).map(Some)
    }

    fn reservation(
        session: &SessionId,
        slot: Arc<Slot>,
        state: &mut SlotState,
    ) -> Result<WakeReservation, WakeError> {
        if state.idle {
            return Err(WakeError::ExclusiveSession);
        }
        let (cancel, cancelled) = watch::channel(false);
        let cancel = Arc::new(cancel);
        {
            state.waiters.retain(|waiter| waiter.strong_count() > 0);
            if state.waiters.len() >= MAX_WAITING {
                return Err(WakeError::WaiterCapacity);
            }
            state.waiters.push(Arc::downgrade(&cancel));
            // Counted before the reservation exists, so a stop that observes
            // this owner can wait for it to end. Nothing can drop it before
            // `OwnerLife` is constructed below.
            state.owners += 1;
        }
        Ok(WakeReservation {
            session: session.clone(),
            slot: Arc::clone(&slot),
            capacity: Arc::new(Mutex::new(None)),
            _cancel: cancel,
            cancelled,
            _workspace: None,
            interrupt_wait: None,
            _life: Arc::new(OwnerLife {
                slot,
                released: false,
            }),
        })
    }

    pub fn reserve_for_workspace(
        &self,
        session: &SessionId,
        root: &Path,
    ) -> Result<WakeReservation, WakeError> {
        self.bind_reservation(self.reserve(session)?, root)
    }

    pub fn bind_reservation(
        &self,
        mut wake: WakeReservation,
        root: &Path,
    ) -> Result<WakeReservation, WakeError> {
        // Preserve admission of an unreadable directory: normal preflight
        // reports it as not-run-yet before promotion. Every live wake must
        // bind the canonical root again at that preflight boundary.
        if let Ok(root) = workspace_key(root) {
            self.bind_workspace(&mut wake, root)?;
        }
        Ok(wake)
    }

    fn bind_workspace(&self, wake: &mut WakeReservation, root: PathBuf) -> Result<(), WakeError> {
        if wake
            ._workspace
            .as_ref()
            .is_some_and(|(held, _, _)| held == &root)
        {
            return Ok(());
        }
        let (slot, permit) = self.workspace_capacity(&root, false)?;
        // Acquire the new identity before releasing the prior identity.
        wake._workspace = Some((root, slot, permit));
        Ok(())
    }

    pub fn reserve_workspace_idle(
        &self,
        root: &Path,
    ) -> Result<WorkspaceIdleReservation, WakeError> {
        let root = workspace_key(root)?;
        let (slot, capacity) = self.workspace_capacity(&root, true)?;
        Ok(WorkspaceIdleReservation {
            root,
            _slot: slot,
            _capacity: capacity,
        })
    }

    /// The catalog lock covers overlap inspection AND permit acquisition, so
    /// a newly admitted nested workspace cannot race an exclusive parent root.
    fn workspace_capacity(
        &self,
        root: &Path,
        idle: bool,
    ) -> Result<(Arc<Slot>, OwnedSemaphorePermit), WakeError> {
        let max = MAX_ACTIVE_EXECUTIONS;
        let mut slots = self
            .0
            .lock()
            .map_err(|_| WakeError::WorkspaceOwnerUnavailable)?;
        slots.retain(|_, slot| slot.strong_count() > 0);
        for (key, slot) in slots.iter() {
            let SlotKey::Workspace(other) = key else {
                continue;
            };
            if !root.starts_with(other) && !other.starts_with(root) {
                continue;
            }
            if let Some(slot) = slot.upgrade() {
                let available = slot.capacity.available_permits();
                if (idle && available < max) || (!idle && available == 0) {
                    return Err(WakeError::OverlappingWorkspace);
                }
            }
        }
        let key = SlotKey::Workspace(root.to_path_buf());
        let slot = match slots.get(&key).and_then(Weak::upgrade) {
            Some(slot) => slot,
            None => {
                if slots.len() >= 2 * max {
                    return Err(WakeError::WorkspaceCapacity);
                }
                let slot = Arc::new(Slot {
                    custody: Arc::new(tokio::sync::Mutex::new(())),
                    capacity: Arc::new(Semaphore::new(max)),
                    owners_settled: tokio::sync::Notify::new(),
                    stop_requested: tokio::sync::Notify::new(),
                    state: Mutex::new(SlotState::default()),
                });
                slots.insert(key, Arc::downgrade(&slot));
                slot
            }
        };
        let count = if idle { max } else { 1 };
        let permit = Arc::clone(&slot.capacity)
            .try_acquire_many_owned(count as u32)
            .map_err(WakeError::WorkspacePermit)?;
        Ok((slot, permit))
    }

    pub fn cancel_waiters(&self, session: &SessionId) {
        let slot = {
            let slots = self
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slots
                .get(&SlotKey::Session(session.clone()))
                .and_then(Weak::upgrade)
        };
        let Some(slot) = slot else {
            return;
        };
        let waiters: Vec<_> = {
            let state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.waiters.iter().filter_map(Weak::upgrade).collect()
        };
        // Never take a watch write lock under the catalog or Slot::state lock:
        // a watch::Ref reader dropping an OwnerLife needs Slot::state.
        for waiter in waiters {
            waiter.send_replace(true);
        }
    }
}

#[cfg(test)]
mod interrupt_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod workspace_custody_tests;
