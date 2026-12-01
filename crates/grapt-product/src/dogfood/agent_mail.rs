//! Reconcile through the existing subagent and inbox owners at safe boundaries.
use grapt_inbox::operation_mail::OperationMailBatch;
use grapt_inbox::InboxGateway;
use grapt_subagent::{DeliveryLimits, SubagentService};
use grapt_types::SessionId;

pub(super) async fn reconcile(gateway: &InboxGateway, parent: &SessionId) -> Result<bool, String> {
    let parent = parent.clone();
    gateway
        .exclusive(move |inbox| reconcile_on(inbox.store_mut(), &parent))
        .await
        .map_err(|error| error.to_string())?
}

fn reconcile_on(store: &mut grapt_store::EventStore, parent: &SessionId) -> Result<bool, String> {
    SubagentService::acknowledge_presented_on(store, parent).map_err(|error| error.to_string())?;
    if OperationMailBatch::has_unpresented_results(store, parent)? {
        return Ok(true);
    }
    let limits = DeliveryLimits::new(64, 1024 * 1024).ok_or("invalid agent mailbox bounds")?;
    SubagentService::publish_background_on(store, parent, limits)
        .map_err(|error| error.to_string())?;
    OperationMailBatch::has_unpresented(store, parent)
}

pub(super) fn prepare(
    gateway: &InboxGateway,
    parent: &SessionId,
    step: grapt_types::StepNumber,
) -> Result<Option<OperationMailBatch>, String> {
    let parent = parent.clone();
    super::read_projection::blocking(|| {
        gateway.exclusive_blocking(move |inbox| {
            reconcile_on(inbox.store_mut(), &parent)?;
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
    let cause = match SubagentService::child_context_on(store, parent)
        .map_err(|error| error.to_string())?
    {
        Some(context) if matches!(context.status, grapt_subagent::OperationStatus::Running(_)) => {
            SubagentService::followup_cause_on(store, &context.operation)
                .map_err(|error| error.to_string())?
        }
        _ => None,
    };
    OperationMailBatch::prepare_with_priority(store, parent, step, cause.as_ref())
}
