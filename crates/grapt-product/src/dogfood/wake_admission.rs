//! Decide whether an inbox admission advises an execution wake.
use grapt_session::inbox::{AdmitOutcome, WakeDisposition};

pub(crate) fn should_execute(outcome: &AdmitOutcome) -> bool {
    matches!(
        outcome,
        AdmitOutcome::Admitted {
            wake: WakeDisposition::WakeAdvised,
            ..
        } | AdmitOutcome::Reconciled {
            wake: WakeDisposition::WakeAdvised,
        }
    )
}
