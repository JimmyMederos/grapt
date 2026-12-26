//! Publish a successful degraded request through the existing notice owner.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use grapt_api::DogfoodEventHub;
use grapt_session::inbox::InboxGateway;
use grapt_session::notice::ContextEstimate;
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::{DeterministicAuthorities, ExecutionId, SessionId};

use crate::history_notices::CONTEXT_TRIM_LABEL as LABEL;

#[derive(Debug, thiserror::Error)]
pub(crate) enum TrimNoticeError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Notice(#[from] grapt_session::notice::NoticeError),
}

pub(crate) struct TrimFeedback {
    gateway: InboxGateway,
    ids: Arc<OsRandomIds>,
    clock: Arc<SystemClock>,
    hub: Arc<DogfoodEventHub>,
    session: SessionId,
    execution: ExecutionId,
    trimmed: Arc<AtomicBool>,
}
impl TrimFeedback {
    pub(crate) fn new(
        gateway: InboxGateway,
        ids: Arc<OsRandomIds>,
        clock: Arc<SystemClock>,
        hub: Arc<DogfoodEventHub>,
        session: SessionId,
        execution: ExecutionId,
        trimmed: Arc<AtomicBool>,
    ) -> Self {
        Self {
            gateway,
            ids,
            clock,
            hub,
            session,
            execution,
            trimmed,
        }
    }
    pub(crate) fn record(
        &self,
        estimate: ContextEstimate,
        window_floor: Option<grapt_types::EventSeq>,
    ) -> Result<(), TrimNoticeError> {
        self.trimmed.store(true, Ordering::Release);
        let ids = Arc::clone(&self.ids);
        let clock = Arc::clone(&self.clock);
        let session = self.session.clone();
        let execution = self.execution.clone();
        super::read_projection::blocking(|| {
            self.gateway.exclusive_blocking(move |inbox| {
                let authorities = DeterministicAuthorities::new(&*clock, &*ids);
                grapt_session::notice::record_context_trimmed(
                    inbox.store_mut(),
                    &authorities,
                    &session,
                    &execution,
                    estimate,
                    window_floor,
                )
            })
        })??;
        grapt_extensions::server_log::info(format_args!(
            "session {}: {LABEL}; local estimate {} -> {}, reserve {}, budget {}",
            self.session, estimate.before, estimate.after, estimate.output_reserve, estimate.budget
        ));
        self.hub.reconcile_because(
            grapt_api::ReconcileReason::UnpublishedAdvisoryNotice,
            "context trimmed notice committed",
        );
        Ok(())
    }
}
