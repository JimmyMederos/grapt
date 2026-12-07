//! Publish a successful degraded request through the existing notice owner.
use std::sync::Arc;

use grapt_api::DogfoodEventHub;
use grapt_session::inbox::InboxGateway;
use grapt_session::notice::{ContextEstimate, ContextTrimNotice};
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::{DeterministicAuthorities, ExecutionId, SessionId};

use super::wire_dto::decode;

pub(in crate::dogfood) const LABEL: &str = "Context trimmed: older complete exchanges were omitted from this request because automatic compaction could not reduce the context enough. Current instructions, authorization and the latest user prompt are retained; your durable history is intact.";

pub(in crate::dogfood) struct TrimFeedback {
    gateway: InboxGateway,
    ids: Arc<OsRandomIds>,
    clock: Arc<SystemClock>,
    hub: Arc<DogfoodEventHub>,
    session: SessionId,
    execution: ExecutionId,
}
impl TrimFeedback {
    pub(super) fn new(
        gateway: InboxGateway,
        ids: Arc<OsRandomIds>,
        clock: Arc<SystemClock>,
        hub: Arc<DogfoodEventHub>,
        session: SessionId,
        execution: ExecutionId,
    ) -> Self {
        Self {
            gateway,
            ids,
            clock,
            hub,
            session,
            execution,
        }
    }
    pub(in crate::dogfood) fn record(
        &self,
        estimate: ContextEstimate,
        window_floor: Option<grapt_types::EventSeq>,
    ) -> Result<(), String> {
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
        })
        .map_err(|error| error.to_string())??;
        crate::server_log::info(format_args!(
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
pub(in crate::dogfood) fn row(notice: ContextTrimNotice) -> Result<(u64, String, String), String> {
    let suffix = notice
        .position
        .event
        .as_str()
        .strip_prefix("evt_")
        .ok_or("context trim event has no prefix")?;
    let id = format!("msg_{suffix}");
    let message: grapt_api::u3a::SessionMessageSystemDto = decode(serde_json::json!({
        "type":"system", "id":id, "time":{"created":notice.position.created_ms}, "text":LABEL,
        "metadata":{"contextTrimmed":true,"executionID":notice.execution.as_str(),"contextEstimate":notice.estimate.metadata(),
            "omittedBeforeSeq":notice.window_floor.map(grapt_types::EventSeq::value)}
    }))?;
    let raw = serde_json::to_string(&message).map_err(|error| error.to_string())?;
    Ok((notice.position.seq, id, raw))
}
