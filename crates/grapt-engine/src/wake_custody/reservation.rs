use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use grapt_types::SessionId;
use tokio::sync::{watch, OwnedMutexGuard, OwnedSemaphorePermit};

use super::{workspace_key, OwnerLife, Slot, WakeError, WakeSlots};

#[derive(Debug)]
pub struct WakeReservation {
    pub(super) session: SessionId,
    pub(super) slot: Arc<Slot>,
    /// Taken only when this owner actually enters custody, never while it
    /// waits for its predecessor: a parked owner is not running, so it must
    /// not spend the allowance that bounds running work. The cell is shared
    /// with `completion()`, so retained child and native settlement keeps the
    /// permit until the last holder ends.
    pub(super) capacity: Arc<Mutex<Option<Arc<OwnedSemaphorePermit>>>>,
    pub(super) _cancel: Arc<watch::Sender<bool>>,
    pub(super) cancelled: watch::Receiver<bool>,
    pub(super) _workspace: Option<(PathBuf, Arc<Slot>, OwnedSemaphorePermit)>,
    pub(super) interrupt_wait: Option<Duration>,
    /// Counted from admission until the last holder ends; see [`OwnerLife`].
    pub(super) _life: Arc<OwnerLife>,
}

pub struct IdleReservation {
    pub(super) slot: Arc<Slot>,
    pub(super) capacity: Option<OwnedSemaphorePermit>,
    #[cfg(test)]
    pub(super) after_capacity_release: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for IdleReservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IdleReservation")
            .field("slot", &self.slot)
            .field("capacity", &self.capacity)
            .finish()
    }
}

impl IdleReservation {
    /// Resolves once a stop is reserved for this Session. A stop drains every
    /// permit this reservation holds, so the holder ends its work and drops it.
    pub fn stopped(&self) -> impl std::future::Future<Output = ()> + Send {
        // Only the slot is carried, so the future never borrows the holder.
        let slot = Arc::clone(&self.slot);
        async move {
            loop {
                // Registered before the read, so a stop between the two still wakes.
                let notified = slot.stop_requested.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if slot
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .stopping
                {
                    return;
                }
                notified.await;
            }
        }
    }
}

impl Drop for IdleReservation {
    fn drop(&mut self) {
        // Clear the flag and release the permits under one state-lock hold, so
        // no reservation observes either half of the handoff. Releasing the
        // permits first left a gap: a second idle reservation took them and set
        // `idle`, and this drop then cleared that reservation's flag, reopening
        // admission while it still expected exclusive custody. Every full-permit
        // acquisition and every `idle` read happens under this lock, so holding
        // it across both changes makes the handoff atomic.
        let mut state = self.slot.state.lock().unwrap_or_else(|p| p.into_inner());
        state.idle = false;
        drop(self.capacity.take());
        // The probe observes the handoff from inside it. It must find the state
        // lock held: an atomic handoff is exactly what a successor must not
        // be able to interrupt.
        #[cfg(test)]
        if let Some(probe) = self.after_capacity_release.take() {
            probe();
        }
        drop(state);
    }
}

#[derive(Debug)]
pub struct WakeCompletion {
    _slot: Arc<Slot>,
    /// Shares the reservation's permit cell, so the permit lives until the
    /// last holder ends, including retained child and native settlement.
    _capacity: Arc<Mutex<Option<Arc<OwnedSemaphorePermit>>>>,
    /// Shares the reservation's lifecycle, so a stop sees this owner until the
    /// last retained handle ends, not only until the permit is released.
    _life: Arc<OwnerLife>,
}

#[derive(Debug)]
pub struct WorkspaceIdleReservation {
    pub(super) root: PathBuf,
    pub(super) _slot: Arc<Slot>,
    pub(super) _capacity: OwnedSemaphorePermit,
}

impl WorkspaceIdleReservation {
    pub fn matches(&self, root: &Path) -> bool {
        workspace_key(root).is_ok_and(|root| root == self.root)
    }
}

/// Keeps the Session's async custody mutex held across terminal SSE publication
/// after wake admission and active-registry state have already released.
#[derive(Debug)]
pub struct CustodyHold {
    _custody: OwnedMutexGuard<()>,
    /// Keeps this Session's `Slot` pinned in `WakeSlots`'s weak catalog until
    /// terminal SSE publication finishes, so a successor arriving while `owners
    /// == 0` attaches to the same `custody` mutex instead of allocating a fresh
    /// `Slot` and racing past this hold.
    _slot: Arc<Slot>,
}

#[derive(Debug)]
pub struct WakeGuard {
    _custody: OwnedMutexGuard<()>,
    _reservation: WakeReservation,
}

impl WakeGuard {
    pub(super) fn cancellation(&self) -> watch::Receiver<bool> {
        self._reservation.cancellation()
    }

    pub fn require_session(&self, session: &SessionId) -> Result<(), WakeError> {
        if self._reservation.session != *session {
            return Err(WakeError::WrongSession);
        }
        Ok(())
    }

    /// Bind the final preflight directory while this guard still owns the
    /// entire wake. A changed alias cannot bypass an idle restore owner.
    pub fn bind_workspace(&mut self, slots: &WakeSlots, root: &Path) -> Result<PathBuf, WakeError> {
        let root = workspace_key(root)?;
        slots.bind_workspace(&mut self._reservation, root.clone())?;
        Ok(root)
    }

    /// Release wake admission under `Slot::state` (outer), then run `inner`
    /// while holding `Slot::state`, keeping the Session's async `custody` mutex
    /// alive in the returned [`CustodyHold`] until terminal SSE frames publish.
    ///
    /// This enforces the single global lock order `Slot::state` ->
    /// `LiveActiveExecutions::sessions` while ensuring idle-only operations and
    /// stop drains see the wake slot free the moment the Session leaves the
    /// active registry.
    pub fn release_admission_with<R>(
        self,
        completion: Option<WakeCompletion>,
        inner: impl FnOnce() -> R,
    ) -> (CustodyHold, R) {
        let WakeGuard {
            _custody,
            _reservation,
        } = self;
        let WakeReservation {
            slot,
            capacity,
            _cancel,
            cancelled,
            _workspace,
            _life,
            ..
        } = _reservation;
        // Declared before `state` so even if `inner` unwinds, `slot.state`
        // unlocks before any retained `Arc<OwnerLife>` or foreign completion
        // can run `OwnerLife::drop`.
        let mut retained_life: Option<Arc<OwnerLife>> = None;
        let mut foreign_completion: Option<WakeCompletion> = None;
        let mut state = slot.lock_state();
        drop(cancelled);
        drop(_cancel);
        state.waiters.retain(|waiter| waiter.strong_count() > 0);
        drop(_workspace);
        match completion {
            Some(matching) if Arc::ptr_eq(&matching._life, &_life) => {
                // `_life` is still held here, so dropping the matching receipt
                // cannot trigger `OwnerLife::drop` under `slot.state`.
                drop(matching);
            }
            other => foreign_completion = other,
        }
        match Arc::try_unwrap(_life) {
            Ok(life) => {
                let permit = lock_capacity_cell(&capacity).take();
                drop(permit);
                life.release_under_lock(&mut state);
            }
            Err(life) => retained_life = Some(life),
        }
        let result = inner();
        drop(state);
        drop(retained_life);
        drop(foreign_completion);
        (
            CustodyHold {
                _custody,
                _slot: slot,
            },
            result,
        )
    }
}

fn lock_capacity_cell(
    capacity: &Mutex<Option<Arc<OwnedSemaphorePermit>>>,
) -> std::sync::MutexGuard<'_, Option<Arc<OwnedSemaphorePermit>>> {
    capacity
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl WakeReservation {
    /// Retain admission for nested helpers without acquiring execution's mutex.
    /// The helper itself is running work, so it takes the running allowance for
    /// its own lifetime and keeps a rewind out.
    pub async fn run_activity<T, E: From<WakeError>>(
        mut self,
        future: impl std::future::Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let capacity = self.take_capacity()?;
        let result = {
            tokio::pin!(future);
            if *self.cancelled.borrow() {
                Err(WakeError::ActivityCancelled.into())
            } else {
                tokio::select! {
                    biased;
                    _ = self.cancelled.changed() => Err(WakeError::ActivityCancelled.into()),
                    result = &mut future => result,
                }
            }
        };
        // Drop the helper future before releasing its admission permit.
        drop(capacity);
        drop(self);
        result
    }

    /// Take the Session's running allowance for custody this owner has won.
    /// A refused acquisition leaves the wake queued instead of running.
    pub(super) fn take_capacity(&self) -> Result<Arc<OwnedSemaphorePermit>, WakeError> {
        let mut held = lock_capacity_cell(&self.capacity);
        if let Some(capacity) = held.as_ref() {
            return Ok(Arc::clone(capacity));
        }
        let capacity = Arc::new(
            Arc::clone(&self.slot.capacity)
                .try_acquire_owned()
                .map_err(WakeError::RunningCapacity)?,
        );
        *held = Some(Arc::clone(&capacity));
        Ok(capacity)
    }

    /// The outer service-owned task retains this receipt through child/native settlement.
    pub fn completion(&self) -> WakeCompletion {
        WakeCompletion {
            _slot: Arc::clone(&self.slot),
            _capacity: Arc::clone(&self.capacity),
            _life: Arc::clone(&self._life),
        }
    }

    pub fn cancelled_result(restarting: bool) -> Result<Option<WakeGuard>, WakeError> {
        if restarting {
            Err(WakeError::RestartCancelled)
        } else {
            Ok(None)
        }
    }

    /// The owned wake survives an HTTP disconnect, but cannot acknowledge a
    /// queued-message restart until the interrupted owner has released custody.
    pub fn after_interrupt(mut self) -> Self {
        self.interrupt_wait = Some(Duration::from_secs(10));
        self
    }

    pub fn cancellation(&self) -> watch::Receiver<bool> {
        self.cancelled.clone()
    }

    pub async fn enter(
        mut self,
        on_parked: impl FnOnce(),
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<Option<WakeGuard>, WakeError> {
        if *self.cancelled.borrow() || *shutdown.borrow() {
            return Self::cancelled_result(self.interrupt_wait.is_some());
        }
        // Tokio's FIFO mutex preserves order among waiting custody owners.
        let custody = match Arc::clone(&self.slot.custody).try_lock_owned() {
            Ok(custody) => custody,
            Err(_) => {
                // The response acknowledges the committed INPUT, not an
                // ExecutionId or a promise to make another provider call.
                // When we are the sole admitted owner (`live_owners == 1`), the
                // predecessor has already settled its execution and is only
                // finishing terminal SSE publication under `CustodyHold`: wait
                // for that handoff before acknowledging so a sequential turn
                // registers in `active` before HTTP 200 returns.
                if self.interrupt_wait.is_none() && self.slot.live_owners() > 1 {
                    on_parked();
                }
                let acquire = async {
                    let lock = Arc::clone(&self.slot.custody).lock_owned();
                    match self.interrupt_wait {
                        Some(bound) => tokio::time::timeout(bound, lock)
                            .await
                            .map_err(WakeError::RestartTimeout),
                        None => Ok(lock.await),
                    }
                };
                tokio::select! {
                    biased;
                    _ = self.cancelled.changed() => return Self::cancelled_result(self.interrupt_wait.is_some()),
                    _ = shutdown.changed() => return Self::cancelled_result(self.interrupt_wait.is_some()),
                    custody = acquire => custody?,
                }
            }
        };
        // Cancellation may have raced the successful lock acquisition.
        if *self.cancelled.borrow() || *shutdown.borrow() {
            return Self::cancelled_result(self.interrupt_wait.is_some());
        }
        // Custody is won, so this owner is the Session's one running wake and
        // takes the running allowance only now. An owner parked behind a
        // running turn never spends it, so a burst of rapid submissions is
        // admitted and runs in order instead of being refused at four.
        self.take_capacity()?;
        Ok(Some(WakeGuard {
            _custody: custody,
            _reservation: self,
        }))
    }
}

/// Followup acquires the existing Session custody before its atomic run claim.
/// Passing that same guard onward avoids a second acquisition of its own mutex.
#[derive(Debug)]
pub enum WakeCustody {
    Reserved(WakeReservation),
    Acquired(WakeGuard),
}

impl WakeCustody {
    pub fn restarting(&self) -> bool {
        match self {
            Self::Reserved(wake) => wake.interrupt_wait.is_some(),
            Self::Acquired(wake) => wake._reservation.interrupt_wait.is_some(),
        }
    }

    pub fn cancellation(&self) -> watch::Receiver<bool> {
        match self {
            Self::Reserved(wake) => wake.cancellation(),
            Self::Acquired(wake) => wake.cancellation(),
        }
    }

    pub async fn enter(
        self,
        session: &SessionId,
        on_parked: impl FnOnce(),
        shutdown: watch::Receiver<bool>,
    ) -> Result<Option<WakeGuard>, WakeError> {
        let guard = match self {
            Self::Reserved(reservation) => reservation.enter(on_parked, shutdown.clone()).await?,
            Self::Acquired(guard) => Some(guard),
        };
        let Some(guard) = guard else {
            return Ok(None);
        };
        guard.require_session(session)?;
        if *guard._reservation.cancelled.borrow() || *shutdown.borrow() {
            return WakeReservation::cancelled_result(guard._reservation.interrupt_wait.is_some());
        }
        Ok(Some(guard))
    }
}
