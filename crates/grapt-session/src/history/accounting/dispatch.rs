use super::AccountingError;
use crate::history::accounting_model::{
    AccountingAttempt, AccountingOperation, AccountingSnapshot, MAX_ACCOUNTING_ATTEMPTS,
};
use crate::history::fold::MessageHistory;
use std::collections::HashMap;

pub(super) fn merge(
    snapshot: &mut AccountingSnapshot,
    ledger: grapt_store::provider_attempt_accounting::ProviderAttemptAccounting,
    history: &MessageHistory,
) -> Result<(), AccountingError> {
    let mut indices: HashMap<_, _> = snapshot
        .attempts
        .iter()
        .enumerate()
        .map(|(index, attempt)| (attempt.attempt.clone(), index))
        .collect();
    for accounted in ledger.attempts {
        let record = accounted.record;
        let receipt = record.receipt();
        let id = receipt.attempt();
        let index = if let Some(index) = indices.get(id) {
            *index
        } else {
            if snapshot.attempts.len() == MAX_ACCOUNTING_ATTEMPTS {
                return Err(AccountingError::Bound(
                    "accounting dispatch union exceeds attempt bound",
                ));
            }
            let index = snapshot.attempts.len();
            snapshot.attempts.push(AccountingAttempt {
                attempt: id.clone(),
                request_cache: None,
                terminal_observed: false,
                operation: AccountingOperation::Unknown,
                send_permitted: false,
                unbilled: false,
                step: None,
                selection: None,
                usage: grapt_types::usage::reconcile_recorded_usage(&[])?,
                opening: None,
                first_block: None,
                step_terminal: None,
                completed_at: None,
            });
            indices.insert(id.clone(), index);
            index
        };
        let attempt = &mut snapshot.attempts[index];
        if attempt.step.is_some_and(|step| step != receipt.step()) {
            return Err(AccountingError::Conflict(
                "accounting dispatch disagrees with event Step",
            ));
        }
        if let Some(terminal) = history.terminal_position(receipt.step()) {
            if terminal.event != *record.terminal().event()
                || terminal.created_ms != record.terminal().created_ms()
            {
                return Err(AccountingError::Conflict(
                    "accounting dispatch disagrees with terminal coordinates",
                ));
            }
        }
        attempt.step = Some(receipt.step());
        attempt.send_permitted = true;
        attempt.unbilled = accounted.unbilled;
        attempt.step_terminal = history.step_terminal(receipt.step()).cloned();
        attempt.completed_at = history.completion_at(receipt.step());
    }
    snapshot.operational_coverage_complete = ledger.coverage_complete
        && snapshot
            .attempts
            .iter()
            .all(|attempt| attempt.send_permitted);
    Ok(())
}
