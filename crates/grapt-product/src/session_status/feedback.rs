//! Read-only backoff feedback tied to the active execution identity.
use super::LiveActiveExecutions;
use grapt_api::wire::SessionStatusInfo;
use grapt_runtime::step::RetryNotice;
use grapt_types::{ExecutionId, ProviderId, SessionId};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub(crate) struct RetryFeedback {
    active: Arc<LiveActiveExecutions>,
    session: SessionId,
    execution: ExecutionId,
    provider: ProviderId,
}
/// Advisory ownership follows the compaction future, including cancellation.
pub(crate) struct CompactingGuard(RetryFeedback);
impl Drop for CompactingGuard {
    fn drop(&mut self) {
        self.0
            .active
            .compacting(&self.0.session, &self.0.execution, false);
    }
}
impl RetryFeedback {
    pub(crate) fn attach_input_waits(&self, waits: Arc<crate::human_input::Waits>) {
        self.active
            .attach_input_waits(&self.session, &self.execution, waits);
    }

    pub(crate) fn input_changed(&self) {
        self.active.record_state(
            &self.session,
            &self.execution,
            grapt_session::service_state::Change::Update,
        );
    }

    pub(crate) fn compacting(&self) -> CompactingGuard {
        self.active.compacting(&self.session, &self.execution, true);
        CompactingGuard(self.clone())
    }

    pub(crate) fn new(
        active: Arc<LiveActiveExecutions>,
        session: SessionId,
        execution: ExecutionId,
        provider: ProviderId,
    ) -> Self {
        Self {
            active,
            session,
            execution,
            provider,
        }
    }
    pub(crate) fn provider_waits(&self) -> grapt_runtime::step::ProviderWaits {
        self.active.provider_waits(&self.session, &self.execution)
    }

    pub(crate) fn provider_slot(&self, position: Option<usize>) {
        let Some(emitter) = self.active.status_emitter() else {
            return;
        };
        let status = if let Some(position) = position {
            let Some(status) = emitter.provider_slot_info(&self.provider, position) else {
                return;
            };
            status
        } else {
            SessionStatusInfo::busy()
        };
        self.active.retrying(&self.session, &self.execution, status);
    }

    pub(crate) fn observe(&self, notice: Option<RetryNotice>) {
        let Some(emitter) = self.active.status_emitter() else {
            return;
        };
        let status = match notice {
            Some(notice) => {
                let Some(status) = emitter.waiting_info(&self.provider, notice) else {
                    return;
                };
                status
            }
            None => SessionStatusInfo::busy(),
        };
        self.active.retrying(&self.session, &self.execution, status);
    }
}
