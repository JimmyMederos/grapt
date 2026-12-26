use grapt_session::history::accounting::{
    AccountingAttempt, AccountingOperation, AccountingSnapshot,
};
use grapt_types::{TokenCount, TokenCountError};
use serde_json::{json, Value};

const FIELDS: [&str; 8] = [
    "input_total",
    "input_fresh",
    "legacy_input_ambiguous",
    "output",
    "reasoning",
    "cache_read",
    "cache_write",
    "total",
];

#[derive(Default)]
struct Subtotal {
    // Preserve the first failure of each field until all price and latency
    // checks have succeeded. Missing observations must stay distinct from zero.
    tokens: Option<Result<TokenCount, TokenCountError>>,
    observed: usize,
    unavailable: usize,
}

#[derive(Default)]
pub(super) struct Totals {
    fields: [Subtotal; FIELDS.len()],
    dispatched: usize,
    observed: usize,
    unavailable: usize,
    pending: usize,
}

impl Totals {
    /// Account for a physical attempt and emit its outcome at the same time.
    pub(super) fn observe(&mut self, attempt: &AccountingAttempt) -> Value {
        let usage = &attempt.usage;
        let refresh = matches!(attempt.operation, AccountingOperation::CacheRefresh { .. });
        let unbilled = refresh && attempt.unbilled;
        // A cache refresh has no Step to end it. An unsettled attempt can
        // already have observed usage and still prevent complete coverage.
        let settled = refresh || attempt.step_terminal.is_some();
        self.dispatched += usize::from(attempt.send_permitted);
        self.pending += usize::from(!settled);
        let mut observed = false;
        let fields = [
            usage.input_total(),
            usage.input_fresh(),
            usage.legacy_input(),
            usage.output(),
            usage.reasoning(),
            usage.cache_read(),
            usage.cache_write(),
            usage.total(),
        ];
        for (sum, field) in self.fields.iter_mut().zip(fields) {
            if let Some(field) = field {
                observed = true;
                sum.observed += 1;
                sum.tokens = Some(match sum.tokens {
                    Some(prior) => prior.and_then(|count| count.checked_add(field.count())),
                    None => Ok(field.count()),
                });
            } else if !unbilled {
                sum.unavailable += 1;
            }
        }
        if observed {
            self.observed += 1;
            json!({"status":"observed"})
        } else if unbilled {
            json!({"status":"unbilled","reason":"provider-refused-unbilled"})
        } else if settled {
            self.unavailable += 1;
            json!({"status":"unavailable","reason":"provider-usage-not-recorded"})
        } else {
            json!({"status":"pending","reason":"attempt-not-terminal"})
        }
    }

    pub(super) fn finish(
        self,
        snapshot: &AccountingSnapshot,
    ) -> Result<(Value, Value), TokenCountError> {
        let complete = snapshot.enumeration_complete
            && snapshot.operational_coverage_complete
            && self.pending == 0;
        let mut subtotals = serde_json::Map::new();
        let mut tokens = serde_json::Map::new();
        for (name, sum) in FIELDS.into_iter().zip(self.fields) {
            let count = sum.tokens.transpose()?.map(|v| v.value());
            subtotals.insert(name.into(), json!({"tokens":count,"observed_attempts":sum.observed,
                "unavailable_attempts":sum.unavailable,"scope":"enumerated-attempts-observed-usage-only"}));
            tokens.insert(name.into(), if complete && sum.unavailable == 0 && count.is_some() {
                json!({"status":"observed","tokens":count})
            } else {
                json!({"status":"unavailable","reason":"usage-not-observed-for-every-dispatched-attempt"})
            });
        }
        let session = json!({"status":if complete {"complete"} else {"incomplete"},
            "scope":"dispatched-attempt-outcomes",
            "reason":if !snapshot.enumeration_complete {Some("event-page-bound")}
                else if !snapshot.operational_coverage_complete {Some("historical-attempt-coverage-unavailable")}
                else if self.pending != 0 {Some("attempt-not-terminal")} else {None},
            "dispatched_attempts":self.dispatched,
            "observed_usage_attempts":self.observed,"unavailable_usage_attempts":self.unavailable,
            "pending_attempts":self.pending,"tokens":tokens});
        Ok((session, Value::Object(subtotals)))
    }
}
