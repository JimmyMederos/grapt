//! One call the run can do without, inside its allowance.

use super::{BudgetState, Ledger, Reservation, SpendBudget};
use grapt_types::MoneyUsd;

/// An admitted optional call. Dropped once sent, it charges its ceiling: what
/// it billed is unknown, and at most that. The run it serves keeps the rest.
#[derive(Debug)]
pub struct OptionalSpend {
    budget: SpendBudget,
    ceiling: MoneyUsd,
    reservation: Reservation,
    sent: bool,
}

impl SpendBudget {
    /// Admit a call billing at most `ceiling` when that leaves the limit
    /// unreached beside everything in flight. It never waits for room, and is
    /// never let past the limit for being alone.
    pub fn reserve_optional(&self, ceiling: MoneyUsd) -> Option<OptionalSpend> {
        let mut admitted = None;
        self.0.send_if_modified(|ledger| {
            if ledger.leaves_room_for(ceiling) {
                admitted = ledger.admit(Some(ceiling)).ok().flatten();
            }
            admitted.is_some()
        });
        admitted.map(|reservation| OptionalSpend {
            budget: self.clone(),
            ceiling,
            reservation,
            sent: false,
        })
    }

    /// Wait until an in-flight call settles and leaves room for `ceiling`, or
    /// return `false` once nothing is in flight that could free room (or the
    /// allowance closes).
    pub async fn wait_optional_room(&self, ceiling: MoneyUsd) -> bool {
        let mut ledger = self.0.subscribe();
        loop {
            let current = *ledger.borrow_and_update();
            if current.leaves_room_for(ceiling) {
                return true;
            }
            if !matches!(current.state, BudgetState::Open { .. }) || current.in_flight.calls == 0 {
                return false;
            }
            if ledger.changed().await.is_err() {
                return false;
            }
        }
    }
}

impl Ledger {
    fn leaves_room_for(&self, ceiling: MoneyUsd) -> bool {
        let BudgetState::Open { limit, spent } = self.state else {
            return false;
        };
        let reserved = super::picos_to_usd(self.in_flight.reserved_picos);
        self.in_flight.unbounded == 0
            && super::ceiling_picos(ceiling).is_some()
            && reserved
                .and_then(|reserved| spent.checked_add(reserved)?.checked_add(ceiling))
                .is_ok_and(|total| total < limit.amount())
    }
}

impl OptionalSpend {
    /// The call's first byte may leave now.
    pub fn sent(&mut self) {
        self.sent = true;
    }

    /// The call billed `cost`.
    pub fn settle(mut self, cost: MoneyUsd) {
        self.sent = false;
        self.budget.charge(Ok(cost));
    }
}

impl Drop for OptionalSpend {
    fn drop(&mut self) {
        if self.sent {
            self.budget.charge(Ok(self.ceiling));
        }
        self.budget.release(self.reservation);
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn budget(limit: f64) -> Result<SpendBudget, &'static str> {
        Ok(SpendBudget::new(UsdLimit::new(limit).ok_or("limit")?))
    }

    fn spent(budget: &SpendBudget) -> Option<f64> {
        match budget.0.borrow().state {
            BudgetState::Open { spent, .. } => Some(spent.amount()),
            BudgetState::Stopped(_) => None,
        }
    }

    #[tokio::test]
    async fn an_optional_call_needs_room_below_the_limit() -> TestResult {
        let budget = budget(1.0)?;
        let usd = MoneyUsd::new;
        // Alone, a call the run needs is admitted past the limit; this is not.
        assert!(budget.reserve_optional(usd(1.0)?).is_none());
        assert!(!budget.wait_optional_room(usd(1.0)?).await);
        let held = budget.reserve(Some(usd(0.6)?)).await?;
        assert!(budget.reserve_optional(usd(0.4)?).is_none());
        let (waiting, need) = (budget.clone(), usd(0.5)?);
        let waiter = tokio::spawn(async move { waiting.wait_optional_room(need).await });
        tokio::task::yield_now().await;
        let beside = budget.reserve_optional(usd(0.3)?).ok_or("room")?;
        assert!(budget.reserve_optional(usd(0.2)?).is_none());
        drop(beside);
        budget.release(held);
        assert!(waiter.await?);
        // Beside a call whose bill has no bound, there is no known room.
        let unbounded = budget.reserve(None).await?;
        assert!(budget.reserve_optional(usd(0.1)?).is_none());
        budget.release(unbounded);
        assert_eq!(spent(&budget), Some(0.0));
        assert_eq!(budget.0.borrow().in_flight.calls, 0);
        Ok(())
    }

    #[test]
    fn an_optional_call_charges_its_bill_or_its_ceiling_and_never_stops_the_run() -> TestResult {
        let budget = budget(1.0)?;
        let take = || -> Result<OptionalSpend, Box<dyn std::error::Error>> {
            let ceiling = MoneyUsd::new(0.25)?;
            Ok(budget.reserve_optional(ceiling).ok_or("room")?)
        };
        drop(take()?);
        assert_eq!(spent(&budget), Some(0.0), "an unsent call bills nothing");
        let mut settled = take()?;
        settled.sent();
        settled.settle(MoneyUsd::new(0.125)?);
        assert_eq!(spent(&budget), Some(0.125));
        let mut cut = take()?;
        cut.sent();
        drop(cut);
        assert_eq!(spent(&budget), Some(0.375));
        assert_eq!(budget.0.borrow().in_flight.reserved_picos, 0);
        assert!(budget.check().is_ok());
        Ok(())
    }
}
