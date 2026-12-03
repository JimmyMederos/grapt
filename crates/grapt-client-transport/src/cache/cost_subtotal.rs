//! The estimated API cost of the assistant rows a summary has folded.
use super::usd_amount;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct CostSubtotal {
    usd: f64,
    measured: usize,
    unreported: usize,
    overflow: bool,
}

impl CostSubtotal {
    /// Fold one assistant row's estimate; a missing or invalid one is unpriced.
    pub(super) fn observe(&mut self, estimated: Option<f64>) {
        match estimated.filter(|amount| amount.is_finite() && *amount >= 0.0) {
            Some(amount) => {
                self.measured = self.measured.saturating_add(1);
                let sum = self.usd + amount;
                if sum.is_finite() {
                    self.usd = sum;
                } else {
                    self.overflow = true;
                }
            }
            None => self.unreported = self.unreported.saturating_add(1),
        }
    }

    /// Fold a newer window's subtotal in after this older one.
    pub(super) fn append(&mut self, newer: Self) {
        self.usd += newer.usd;
        self.overflow |= newer.overflow || !self.usd.is_finite();
        self.measured = self.measured.saturating_add(newer.measured);
        self.unreported = self.unreported.saturating_add(newer.unreported);
    }

    pub(super) fn status(&self, history_complete: bool) -> String {
        if self.overflow {
            return "unavailable: estimate overflow".into();
        }
        if self.measured == 0 {
            return "unavailable: pricing or usage unreported".into();
        }
        let coverage = if history_complete && self.unreported == 0 {
            "assistant history".to_owned()
        } else {
            format!(
                "subtotal; {} unpriced; history {}",
                crate::format::count(self.unreported as u64),
                if history_complete {
                    "complete"
                } else {
                    "incomplete"
                }
            )
        };
        format!(
            "estimated API USD {} ({coverage}; retries/compaction excluded)",
            usd_amount(self.usd)
        )
    }
}
