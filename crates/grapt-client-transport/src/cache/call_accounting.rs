//! Per-call accounting evidence folded from assistant rows.
use super::{CallObservation, ObservedCalls};

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct CallAccounting {
    observed: Option<ObservedCalls>,
    capture_changed: bool,
    unreadable: bool,
}

impl CallAccounting {
    pub(super) fn observe(&mut self, observation: Option<CallObservation>) {
        match observation {
            Some(CallObservation::Unreadable) => self.unreadable = true,
            Some(CallObservation::Reported(newer)) => self.merge(newer),
            None => {}
        }
    }

    fn merge(&mut self, newer: ObservedCalls) {
        match self.observed {
            Some(older) if older.scope != newer.scope => self.capture_changed = true,
            Some(older) => {
                let latest = if older.attempts > newer.attempts {
                    older
                } else {
                    newer
                };
                // Refreshed rows and live updates can carry older snapshots.
                // Missing evidence never recovers within the same capture.
                self.observed = Some(ObservedCalls {
                    cost: latest.cost.preserve_gaps(older.cost, newer.cost),
                    unreported: older.unreported.max(newer.unreported),
                    loss: older.loss.max(newer.loss),
                    overflow: older.overflow || newer.overflow,
                    write: match (older.write, newer.write) {
                        (Some(_), Some(_)) => latest.write,
                        _ => None,
                    },
                    ..latest
                });
            }
            None => self.observed = Some(newer),
        }
    }

    /// Fold a newer window's accounting in after this older one.
    pub(super) fn append(&mut self, newer: Self) {
        if let Some(calls) = newer.observed {
            self.merge(calls);
        }
        self.capture_changed |= newer.capture_changed;
        self.unreadable |= newer.unreadable;
    }

    pub(super) fn status(&self) -> Option<String> {
        if self.unreadable {
            return Some("calls - · accounting data unreadable".to_owned());
        }
        if self.capture_changed {
            return Some("calls - · capture changed during history refresh".to_owned());
        }
        self.observed.map(ObservedCalls::status)
    }
}
