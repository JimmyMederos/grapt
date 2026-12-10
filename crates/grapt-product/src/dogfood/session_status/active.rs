mod shutdown;
mod state;
mod status;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use super::SessionStatusEmitter;
use crate::dogfood::{execution_types::StopReason, human_input::Waits};
use grapt_types::{ExecutionId, SessionId};

#[derive(Debug, Default)]
pub(in crate::dogfood) struct LiveActiveExecutions {
    sessions: Mutex<HashMap<SessionId, ActiveEntry>>,
    /// Sessions whose acknowledged execution is still preparing (MCP startup)
    /// and has no drain yet, each with the signal an interrupt trips.
    preparing: Mutex<HashMap<SessionId, Preparing>>,
    /// The quiescence emitter, present in a live application. `None` keeps the standalone
    /// registries in tests exactly as they were: no edge, no map.
    status: Option<Arc<SessionStatusEmitter>>,
}

#[derive(Debug, Clone)]
struct ActiveEntry {
    execution: ExecutionId,
    retry: Option<grapt_api::wire::SessionStatusInfo>,
    compacting: bool,
    state_available: bool,
    human_input: Option<Arc<Waits>>,
    shutdown: Option<StopReason>,
    cancel: tokio::sync::watch::Sender<bool>,
}

/// One Session's preparation: the signal an interrupt trips, and whether its
/// drain has taken the signal over.
#[derive(Debug)]
struct Preparing {
    cancel: tokio::sync::watch::Sender<bool>,
    handed_off: bool,
}

/// One Session's preparation window; ends when dropped.
pub(in crate::dogfood) struct PreparingGuard<'a> {
    active: &'a LiveActiveExecutions,
    session: SessionId,
}

impl Drop for PreparingGuard<'_> {
    fn drop(&mut self) {
        self.active.lock_preparing().remove(&self.session);
    }
}

pub(in crate::dogfood) struct LiveActiveGuard<'a> {
    active: &'a LiveActiveExecutions,
    session: SessionId,
    execution: ExecutionId,
    released: bool,
}

impl LiveActiveGuard<'_> {
    /// Release this execution from the active registry and run `before_unlock`
    /// while still holding the registry lock, so no observer can see the
    /// Session idle before custody finishes releasing.
    pub(in crate::dogfood) fn release_with(mut self, before_unlock: impl FnOnce()) {
        self.released = true;
        self.active
            .release_state_with(&self.session, &self.execution, before_unlock);
    }
}

impl Drop for LiveActiveGuard<'_> {
    /// Removes only its own execution: a successor that registered after this
    /// one settled keeps its entry.
    fn drop(&mut self) {
        if !self.released {
            self.active.release_state(&self.session, &self.execution);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum ActiveExecutionError {
    #[error("session {0} already has a projected execution")]
    AlreadyProjected(SessionId),
    #[error("the active execution bound is exhausted")]
    Capacity,
    #[error("the active execution identity changed")]
    OwnerMissingOrChanged,
}

// The execution port still exposes cancellation and preflight refusals as text.
impl From<ActiveExecutionError> for String {
    fn from(error: ActiveExecutionError) -> Self {
        error.to_string()
    }
}

impl LiveActiveExecutions {
    pub(in crate::dogfood) fn with_status(emitter: Arc<SessionStatusEmitter>) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            preparing: Mutex::new(HashMap::new()),
            status: Some(emitter),
        }
    }

    pub(in crate::dogfood) fn register(
        &self,
        session: SessionId,
        execution: ExecutionId,
        limit: usize,
    ) -> Result<LiveActiveGuard<'_>, ActiveExecutionError> {
        let mut active = self.lock();
        if active.contains_key(&session) {
            return Err(ActiveExecutionError::AlreadyProjected(session));
        }
        if active.len() >= limit {
            return Err(ActiveExecutionError::Capacity);
        }
        active.insert(
            session.clone(),
            ActiveEntry {
                execution: execution.clone(),
                retry: None,
                compacting: false,
                state_available: true,
                human_input: None,
                shutdown: None,
                cancel: tokio::sync::watch::channel(false).0,
            },
        );
        drop(active);
        Ok(LiveActiveGuard {
            active: self,
            session,
            execution,
            released: false,
        })
    }

    /// `execution` has a durable terminal: it is no longer active to clients,
    /// before its terminal is published. Only that
    /// execution's entry goes; a successor's stays.
    #[cfg(test)]
    pub(in crate::dogfood) fn settle(&self, session: &SessionId, execution: &ExecutionId) {
        self.settle_with(session, execution, || {});
    }

    /// Like [`Self::settle`], running `before_unlock` while the registry lock
    /// is still held after removing `execution`. Releasing wake custody inside
    /// `before_unlock` ensures that once any client sees the Session leave
    /// `/api/session/active` (or receives its idle/terminal event), idle-only
    /// operations and successor prompts immediately see the wake slot free,
    /// while a successor cannot register ahead of the removal.
    pub(in crate::dogfood) fn settle_with(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        before_unlock: impl FnOnce(),
    ) {
        let owe_idle = {
            let mut active = self.lock();
            let owe = if active.get(session).map(|entry| &entry.execution) == Some(execution) {
                active.remove(session);
                if let Some(emitter) = &self.status {
                    emitter.settle_decision(session)
                } else {
                    false
                }
            } else {
                false
            };
            before_unlock();
            owe
        };
        if owe_idle {
            if let Some(emitter) = &self.status {
                emitter.publish_idle(session);
            }
        }
    }

    /// Mark `session` as preparing: it is active to clients from here, and
    /// an interrupt reaches it through the returned signal.
    pub(in crate::dogfood) fn prepare(
        &self,
        session: SessionId,
    ) -> (PreparingGuard<'_>, tokio::sync::watch::Receiver<bool>) {
        let (cancel, cancelled) = self.lock().get(&session).map_or_else(
            || tokio::sync::watch::channel(false),
            |entry| (entry.cancel.clone(), entry.cancel.subscribe()),
        );
        self.lock_preparing().insert(
            session.clone(),
            Preparing {
                cancel,
                handed_off: false,
            },
        );
        // The session is active to clients from here: its quiescence edge is
        // busy, and the prepare-failure paths owe the return to idle through
        // the settle this registry performs when the entry leaves.
        if let Some(emitter) = &self.status {
            emitter.busy(&session);
        }
        let execution = self
            .lock()
            .get(&session)
            .map(|entry| entry.execution.clone());
        if let Some(execution) = execution {
            self.record_state(
                &session,
                &execution,
                grapt_session::service_state::Change::Start,
            );
        }
        (
            PreparingGuard {
                active: self,
                session,
            },
            cancelled,
        )
    }

    /// Interrupt a preparing Session; `false` when it is not preparing.
    /// After the hand-off the drain's own slot receives interrupts instead.
    pub(in crate::dogfood) fn cancel_preparing(&self, session: &SessionId) -> bool {
        self.lock_preparing().get(session).is_some_and(|preparing| {
            !preparing.handed_off && {
                preparing.cancel.send_replace(true);
                true
            }
        })
    }

    /// Hand `session`'s preparation to the drain it now owns: whether it was
    /// interrupted. Called under the coordinator's slot lock as the drain is
    /// claimed, so every interrupt lands either here or on the drain's slot.
    /// The Session stays projected as active until its run ends.
    pub(in crate::dogfood) fn hand_off(&self, session: &SessionId) -> bool {
        self.lock_preparing()
            .get_mut(session)
            .is_some_and(|preparing| {
                preparing.handed_off = true;
                *preparing.cancel.borrow()
            })
    }

    /// The executions clients see as active: those the coordinator drains,
    /// those still preparing before their drain exists, and those in an active
    /// retry loop while waiting to re-enter execution.
    pub(in crate::dogfood) fn projected(
        &self,
        running: Vec<SessionId>,
    ) -> Vec<(SessionId, ExecutionId)> {
        let active = self.lock();
        let preparing: Vec<SessionId> = self.lock_preparing().keys().cloned().collect();
        let mut sessions = running;
        for session in preparing {
            if !sessions.contains(&session) {
                sessions.push(session);
            }
        }
        let mut retrying: Vec<SessionId> = active
            .iter()
            .filter(|(_, entry)| entry.retry.is_some())
            .map(|(session, _)| session.clone())
            .collect();
        retrying.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        for session in retrying {
            if !sessions.contains(&session) {
                sessions.push(session);
            }
        }
        sessions
            .into_iter()
            .filter_map(|session| {
                active
                    .get(&session)
                    .cloned()
                    .map(|entry| (session, entry.execution))
            })
            .collect()
    }

    pub(in crate::dogfood) fn validate(
        &self,
        session: &SessionId,
        expected: Option<&ExecutionId>,
    ) -> Result<(), ActiveExecutionError> {
        if expected.is_some_and(|execution| {
            self.lock().get(session).map(|entry| &entry.execution) != Some(execution)
        }) {
            return Err(ActiveExecutionError::OwnerMissingOrChanged);
        }
        Ok(())
    }

    /// Identity checking and signalling share one lock, but no store or hub
    /// lock: the receiver belongs to this execution even after it settles.
    pub(in crate::dogfood) fn cancel_execution(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
    ) -> Result<(), ActiveExecutionError> {
        self.cancel_target(session, Some(execution)).map(|_| ())
    }

    /// Capture exactly the execution signalled while its registry lock is held.
    pub(in crate::dogfood) fn cancel_target(
        &self,
        session: &SessionId,
        expected: Option<&ExecutionId>,
    ) -> Result<Option<ExecutionId>, ActiveExecutionError> {
        let active = self.lock();
        let entry = active.get(session);
        if expected.is_some_and(|expected| entry.map(|entry| &entry.execution) != Some(expected)) {
            return Err(ActiveExecutionError::OwnerMissingOrChanged);
        }
        Ok(entry.map(|entry| {
            entry.cancel.send_replace(true);
            entry.execution.clone()
        }))
    }

    /// The sessions the status registry lists as active: the registered
    /// executions and the ones still preparing before their drain exists,
    /// in a deterministic order.
    ///
    /// A preparation whose drain registered and then settled is residue the
    /// run's guard still carries: it must not revive a settled execution for
    /// hydration while the ordinary projection has already gone empty
    ///. The authoritative
    /// lifecycle is the registry map — a handed-off preparation adds nothing
    /// of its own once its entry settled, and the preparing-before-drain
    /// coverage and successor protection stand as before.
    fn listed_sessions(
        active: &HashMap<SessionId, ActiveEntry>,
        preparing: &HashMap<SessionId, Preparing>,
    ) -> Vec<SessionId> {
        let mut sessions: Vec<SessionId> = active.keys().cloned().collect();
        for (session, entry) in preparing.iter() {
            let preparing_before_drain = !entry.handed_off && !active.contains_key(session);
            if preparing_before_drain && !sessions.contains(session) {
                sessions.push(session.clone());
            }
        }
        sessions.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        sessions
    }

    /// The production hydration offer: list the sessions the registry
    /// shows active and offer each one's busy to the snapshot, while the
    /// registry lock is held across the capture and the offers. A
    /// concurrent settle is ordered against the offer's debt record: it
    /// has either already removed the session, so the session is not
    /// listed and no stale busy is queued with no debt, or it lands after
    /// the record, so its decision removes the debt and publishes the
    /// matching idle. A stale busy is never queued and a debt is never
    /// orphaned. The
    /// listing is sorted so the snapshot's busy frames keep their
    /// deterministic order. Returns the listed sessions so the caller can
    /// run the idle half, which skips exactly those.
    fn lock_preparing(&self) -> MutexGuard<'_, HashMap<SessionId, Preparing>> {
        match self.preparing.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<SessionId, ActiveEntry>> {
        match self.sessions.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod retry_feedback_tests;
