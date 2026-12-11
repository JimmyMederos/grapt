//! Reconcile through the existing subagent and inbox owners at safe boundaries.
use grapt_session::inbox::operation_mail::OperationMailBatch;
use grapt_session::inbox::InboxGateway;
use grapt_session::subagent::{service as subagent_service, DeliveryLimits};
use grapt_types::SessionId;

pub(crate) fn reconcile_on(
    store: &mut grapt_store::EventStore,
    parent: &SessionId,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<bool>, AgentMailError> {
    let limits =
        DeliveryLimits::new(64, 1024 * 1024).ok_or(AgentMailError::InvalidDeliveryLimits)?;
    subagent_service::reconcile_mail_on(store, parent, limits, cancelled)
        .map_err(AgentMailError::ReconcileFailed)
}

pub(crate) fn prepare(
    gateway: &InboxGateway,
    parent: &SessionId,
    step: grapt_types::StepNumber,
) -> Result<Option<OperationMailBatch>, AgentMailError> {
    let parent = parent.clone();
    crate::application::read_projection::blocking(|| {
        gateway.exclusive_blocking(move |inbox| {
            reconcile_on(inbox.store_mut(), &parent, &|| false)?;
            prepare_on(inbox.store(), &parent, step)
        })
    })
    .map_err(AgentMailError::WriterUnavailable)?
}

fn prepare_on(
    store: &grapt_store::EventStore,
    parent: &SessionId,
    step: grapt_types::StepNumber,
) -> Result<Option<OperationMailBatch>, AgentMailError> {
    let cause = match subagent_service::child_context_on(store, parent)
        .map_err(AgentMailError::ChildContextUnreadable)?
    {
        Some(context)
            if matches!(
                context.status,
                grapt_session::subagent::OperationStatus::Running(_)
            ) =>
        {
            subagent_service::followup_cause_on(store, &context.operation)
                .map_err(AgentMailError::FollowupCauseUnreadable)?
        }
        _ => None,
    };
    OperationMailBatch::prepare_with_priority(store, parent, step, cause.as_ref())
        .map_err(AgentMailError::PreparationFailed)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentMailError {
    #[error("invalid agent mailbox bounds")]
    InvalidDeliveryLimits,
    #[error("{0}")]
    ReconcileFailed(#[source] grapt_session::subagent::service::SubagentError),
    #[error("{0}")]
    WriterUnavailable(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    ChildContextUnreadable(#[source] grapt_session::subagent::service::SubagentError),
    #[error("{0}")]
    FollowupCauseUnreadable(#[source] grapt_session::subagent::service::SubagentError),
    #[error("{0}")]
    PreparationFailed(#[source] grapt_session::inbox::operation_mail::OperationMailError),
}

impl From<AgentMailError> for String {
    fn from(error: AgentMailError) -> Self {
        error.to_string()
    }
}
