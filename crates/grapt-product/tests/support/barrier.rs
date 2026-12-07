use super::{PollDeadline, BARRIER_ALLOWANCE};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

struct BarrierState {
    arrived: usize,
    generation: usize,
}

/// Reusable test barrier with a monotonic progress allowance.
///
/// Process fixtures deliberately hold provider responses open. A missing
/// admission must fail with its observed arrival count instead of retaining a
/// carrier until an outer route timeout.
pub(super) struct Barrier {
    parties: usize,
    allowance: Duration,
    state: Mutex<BarrierState>,
    wake: Condvar,
}

impl Barrier {
    pub(super) fn new(parties: usize) -> Self {
        Self::within(parties, BARRIER_ALLOWANCE)
    }

    pub(super) fn within(parties: usize, allowance: Duration) -> Self {
        assert!(parties > 0, "test barrier requires at least one party");
        Self {
            parties,
            allowance,
            state: Mutex::new(BarrierState {
                arrived: 0,
                generation: 0,
            }),
            wake: Condvar::new(),
        }
    }

    pub(super) fn wait(&self) -> usize {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = state.generation;
        assert!(
            state.arrived < self.parties,
            "test barrier admitted more arrivals than parties"
        );
        state.arrived += 1;
        if state.arrived == self.parties {
            state.arrived = 0;
            state.generation = state
                .generation
                .checked_add(1)
                .unwrap_or_else(|| panic!("test barrier generation overflowed"));
            let released = state.generation;
            self.wake.notify_all();
            return released;
        }
        let wait = PollDeadline::within(self.allowance);
        while wait.pending() {
            let (next, _) = match self.wake.wait_timeout(state, Duration::from_millis(250)) {
                Ok(waited) => waited,
                Err(poisoned) => poisoned.into_inner(),
            };
            state = next;
            if state.generation != generation {
                return state.generation;
            }
        }
        panic!(
            "test barrier generation {generation} exceeded its deadline ({wait}); observed {} of {} parties",
            state.arrived, self.parties
        );
    }
}
