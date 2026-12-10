//! The registry supplies owned observations to the session-status owner.
use super::{ActiveEntry, LiveActiveExecutions, PendingActiveRelease, SessionStatusEmitter, Waits};
use crate::dogfood::execution_types::StatusInputs;
use grapt_types::{ExecutionId, SessionId};
use std::sync::Arc;

impl LiveActiveExecutions {
    pub(in crate::dogfood) fn status_emitter(&self) -> Option<&SessionStatusEmitter> {
        self.status.as_deref()
    }

    fn status_inputs_from_entry(&self, session: &SessionId, entry: &ActiveEntry) -> StatusInputs {
        let cancelled = *entry.cancel.borrow();
        StatusInputs {
            execution: entry.execution.clone(),
            retry: entry.retry.clone(),
            phase: entry
                .compacting
                .then_some(grapt_api::wire::SessionStatusPhase::Compacting),
            available: entry.state_available,
            human_input: entry.human_input.as_ref().and_then(|waits| waits.pending()),
            preparing: self
                .lock_preparing()
                .get(session)
                .is_some_and(|entry| !entry.handed_off),
            cancelled,
            shutdown: entry.shutdown,
        }
    }

    pub(in crate::dogfood) fn status_inputs(
        &self,
        session: &SessionId,
        expected: Option<&ExecutionId>,
    ) -> Option<StatusInputs> {
        let active = self.lock();
        let entry = active
            .get(session)
            .filter(|entry| expected.is_none_or(|expected| expected == &entry.execution))?;
        Some(self.status_inputs_from_entry(session, entry))
    }

    pub(in crate::dogfood) fn status_committed(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        available: bool,
    ) {
        if let Some(entry) = self
            .lock()
            .get_mut(session)
            .filter(|entry| &entry.execution == execution)
        {
            entry.state_available = available;
        }
    }

    pub(in crate::dogfood) fn release_state(&self, session: &SessionId, execution: &ExecutionId) {
        self.take_release_state(session, execution).finish();
    }

    pub(in crate::dogfood) fn take_release_state(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
    ) -> PendingActiveRelease<'_> {
        let mut active = self.lock();
        let Some(entry) = active
            .get(session)
            .filter(|entry| &entry.execution == execution)
        else {
            return PendingActiveRelease {
                active: self,
                session: session.clone(),
                execution: execution.clone(),
                owe_idle: false,
                released: None,
            };
        };
        let released = self.status_inputs_from_entry(session, entry);
        active.remove(session);
        let owe_idle = self
            .status
            .as_ref()
            .is_some_and(|emitter| emitter.settle_decision(session));
        drop(active);
        PendingActiveRelease {
            active: self,
            session: session.clone(),
            execution: execution.clone(),
            owe_idle,
            released: Some(released),
        }
    }

    pub(in crate::dogfood) fn attach_input_waits(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        waits: Arc<Waits>,
    ) {
        if let Some(entry) = self
            .lock()
            .get_mut(session)
            .filter(|entry| &entry.execution == execution)
        {
            entry.human_input = Some(waits);
        }
    }
}
