mod shutdown;
mod state;
mod status;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use super::SessionStatusEmitter;
use crate::background_shell::ParkedShells;
use crate::execution_types::StopReason;
use crate::human_input::Waits;
use grapt_types::{ExecutionId, SessionId};

#[derive(Debug, Default)]
pub(crate) struct LiveActiveExecutions {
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
    provider_waits: grapt_runtime::step::ProviderWaits,
    compacting: bool,
    state_available: bool,
    human_input: Option<Arc<Waits>>,
    shutdown: Option<StopReason>,
    cancel: tokio::sync::watch::Sender<bool>,
    /// The Session's event head before this execution could promote input:
    /// every input promoted above it is this execution's. `None` until bound,
    /// and then no input is known to be this execution's.
    history_floor: Option<u64>,
}

/// One Session's preparation: the signal an interrupt trips, and whether its
/// drain has taken the signal over.
#[derive(Debug)]
struct Preparing {
    cancel: tokio::sync::watch::Sender<bool>,
    handed_off: bool,
}

/// One Session's preparation window; ends when dropped.
pub(crate) struct PreparingGuard<'a> {
    active: &'a LiveActiveExecutions,
    session: SessionId,
}

impl Drop for PreparingGuard<'_> {
    fn drop(&mut self) {
        self.active.lock_preparing().remove(&self.session);
    }
}

pub(crate) struct LiveActiveGuard<'a> {
    active: &'a LiveActiveExecutions,
    session: SessionId,
    execution: ExecutionId,
    released: bool,
}

/// Deferred SSE/status publication after an active-registry entry has already
/// been removed under the registry lock.
pub(crate) struct PendingActiveRelease<'a> {
    pub(super) active: &'a LiveActiveExecutions,
    pub(super) session: SessionId,
    pub(super) execution: ExecutionId,
    pub(super) owe_idle: bool,
    pub(super) released: Option<crate::execution_types::StatusInputs>,
}

impl PendingActiveRelease<'_> {
    pub(crate) fn finish(self) {
        self.active
            .publish_idle_if_owed(&self.session, self.owe_idle);
        if let Some(released) = self.released {
            self.active
                .observe_release(&self.session, &self.execution, released);
        }
    }
}

impl<'a> LiveActiveGuard<'a> {
    /// Remove this execution from the active registry and record its settle
    /// decision without publishing SSE frames, disarming `Drop` so it will not
    /// re-lock `sessions`. Call [`LiveActiveExecutions::publish_idle_if_owed`]
    /// after releasing any outer custody lock.
    pub(crate) fn settle_under_lock(mut self) -> bool {
        self.released = true;
        self.active
            .settle_decision_for(&self.session, &self.execution)
    }

    /// Capture status inputs, remove this execution from the active registry,
    /// and record its settle decision under a single `sessions` lock hold,
    /// disarming `Drop`. Call [`PendingActiveRelease::finish`] after releasing
    /// any outer custody lock.
    pub(crate) fn release_under_lock(mut self) -> PendingActiveRelease<'a> {
        self.released = true;
        self.active
            .take_release_state(&self.session, &self.execution)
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
pub(crate) enum ActiveExecutionError {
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
    /// The Sessions parked on a background command, in a live application.
    pub(crate) fn parked_shells(&self) -> Option<Arc<ParkedShells>> {
        self.status.as_ref().map(|status| status.parked_shells())
    }

    pub(crate) fn with_status(emitter: Arc<SessionStatusEmitter>) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            preparing: Mutex::new(HashMap::new()),
            status: Some(emitter),
        }
    }

    pub(crate) fn register(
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
                provider_waits: Default::default(),
                compacting: false,
                state_available: true,
                human_input: None,
                shutdown: None,
                cancel: tokio::sync::watch::channel(false).0,
                history_floor: None,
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

    /// A successor owns a separate signal, even if the old reader is
    /// still being dropped. A stale source gets a detached observation.
    pub(crate) fn provider_waits(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
    ) -> grapt_runtime::step::ProviderWaits {
        self.lock()
            .get(session)
            .filter(|entry| &entry.execution == execution)
            .map(|entry| entry.provider_waits.clone())
            .unwrap_or_default()
    }

    pub(crate) fn provider_waiting(&self, session: &SessionId, execution: &ExecutionId) -> bool {
        self.lock().get(session).is_some_and(|entry| {
            &entry.execution == execution
                && entry.provider_waits.waiting()
                && !*entry.cancel.borrow()
                && entry
                    .human_input
                    .as_ref()
                    .and_then(|waits| waits.pending())
                    .is_none()
        })
    }

    /// Bind `execution`'s history floor: the Session's event head read before
    /// it registered. Only one execution per Session promotes at a time, and
    /// its drain promotes only after registering, so each input promoted
    /// above the floor while it stays registered is its own.
    pub(crate) fn bind_history_floor(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        floor: u64,
    ) {
        if let Some(entry) = self.lock().get_mut(session) {
            if &entry.execution == execution {
                entry.history_floor = Some(floor);
            }
        }
    }

    /// The active execution that promoted the input whose promotion is `seq`,
    /// if one still runs: an input a finished run took names no other run.
    pub(crate) fn promoted_by(&self, session: &SessionId, seq: u64) -> Option<ExecutionId> {
        self.lock().get(session).and_then(|entry| {
            entry
                .history_floor
                .is_some_and(|floor| seq > floor)
                .then(|| entry.execution.clone())
        })
    }

    /// `execution` has a durable terminal: it is no longer active to clients,
    /// before its terminal is published. Only that
    /// execution's entry goes; a successor's stays.
    pub(crate) fn settle(&self, session: &SessionId, execution: &ExecutionId) {
        let owe_idle = self.settle_decision_for(session, execution);
        self.publish_idle_if_owed(session, owe_idle);
    }

    /// Remove `execution` from the active registry and compute whether an idle
    /// edge is owed, without taking any subscriber/hub lock. Callers holding an
    /// outer `Slot::state` lock must invoke [`Self::publish_idle_if_owed`] only
    /// after dropping that outer lock.
    pub(crate) fn settle_decision_for(&self, session: &SessionId, execution: &ExecutionId) -> bool {
        let mut active = self.lock();
        if active.get(session).map(|entry| &entry.execution) == Some(execution) {
            active.remove(session);
            self.status
                .as_ref()
                .is_some_and(|emitter| emitter.settle_decision(session))
        } else {
            false
        }
    }

    /// Publish the idle SSE edge decided by [`Self::settle_decision_for`].
    pub(crate) fn publish_idle_if_owed(&self, session: &SessionId, owe_idle: bool) {
        if owe_idle {
            if let Some(emitter) = &self.status {
                emitter.publish_idle(session);
            }
        }
    }

    /// Mark `session` as preparing: it is active to clients from here, and
    /// an interrupt reaches it through the returned signal.
    pub(crate) fn prepare(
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

    /// Whether a drain that has taken input (`took_input`) may promote more
    /// into its run: not once a stop has reached its execution. Read on the
    /// inbox writer, where a stop of one input's run is reserved, so an
    /// input queued behind that stop stays pending for the run after it.
    pub(crate) fn admits_input(&self, session: &SessionId, took_input: bool) -> bool {
        !took_input
            || !self
                .lock()
                .get(session)
                .is_some_and(|entry| *entry.cancel.borrow())
    }

    /// Interrupt a preparing Session; `false` when it is not preparing.
    /// After the hand-off the drain's own slot receives interrupts instead.
    pub(crate) fn cancel_preparing(&self, session: &SessionId) -> bool {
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
    pub(crate) fn hand_off(&self, session: &SessionId) -> bool {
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
    pub(crate) fn projected(&self, running: Vec<SessionId>) -> Vec<(SessionId, ExecutionId)> {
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

    /// Identity checking and signalling share one lock, but no store or hub
    /// lock: the receiver belongs to this execution even after it settles.
    /// Capture exactly the execution signalled while its registry lock is held.
    pub(crate) fn cancel_target(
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
