//! Reconcile through the existing subagent and inbox owners at safe boundaries.
use grapt_session::inbox::operation_mail::OperationMailBatch;
use grapt_session::inbox::InboxGateway;
use grapt_session::subagent::{service as subagent_service, DeliveryLimits};
use grapt_types::SessionId;

pub(super) fn reconcile_on(
    store: &mut grapt_store::EventStore,
    parent: &SessionId,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<bool>, MailReconcileError> {
    let limits = DeliveryLimits::new(64, 1024 * 1024).ok_or(MailReconcileError::Bounds)?;
    Ok(subagent_service::reconcile_mail_on(
        store, parent, limits, cancelled,
    )?)
}

pub(super) fn prepare(
    gateway: &InboxGateway,
    parent: &SessionId,
    step: grapt_types::StepNumber,
) -> Result<Option<OperationMailBatch>, String> {
    let parent = parent.clone();
    super::read_projection::blocking(|| {
        gateway.exclusive_blocking(move |inbox| {
            reconcile_on(inbox.store_mut(), &parent, &|| false)
                .map_err(|error| error.to_string())?;
            prepare_on(inbox.store(), &parent, step)
        })
    })
    .map_err(|error| error.to_string())?
}

fn prepare_on(
    store: &grapt_store::EventStore,
    parent: &SessionId,
    step: grapt_types::StepNumber,
) -> Result<Option<OperationMailBatch>, String> {
    let cause = match subagent_service::child_context_on(store, parent)
        .map_err(|error| error.to_string())?
    {
        Some(context)
            if matches!(
                context.status,
                grapt_session::subagent::OperationStatus::Running(_)
            ) =>
        {
            subagent_service::followup_cause_on(store, &context.operation)
                .map_err(|error| error.to_string())?
        }
        _ => None,
    };
    OperationMailBatch::prepare_with_priority(store, parent, step, cause.as_ref())
        .map_err(|error| error.to_string())
}

#[derive(Debug, thiserror::Error)]
pub(super) enum MailReconcileError {
    #[error("invalid agent mailbox bounds")]
    Bounds,
    #[error("{0}")]
    Reconcile(#[from] grapt_session::subagent::SubagentError),
}
