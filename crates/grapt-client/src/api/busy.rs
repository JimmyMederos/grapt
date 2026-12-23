//! Bounded retry policy for transient `503 ServiceUnavailableError` (`history-read`) responses.
//!
//! A busy `history-read` response means the server is alive and asked the caller
//! to retry after a short delay (`Retry-After: 1`). It is counted apart from
//! [`super::stall::TransportStreak`]: exhausting busy retries returns the
//! original `503` refusal rather than [`ApiClientError::TransportStalled`], so
//! callers like ACP do not misread a busy server as departed.

use std::time::Duration;

use http::StatusCode;
use serde_json::Value;

use super::stall::MAX_TRANSPORT_STALL_TIME;
use super::ApiClientError;

/// Maximum retry attempts after an initial `history-read` 503.
const MAX_BUSY_RETRIES: u32 = 5;
/// The delay a refusal that names none asks for, as the server's own does.
const DEFAULT_BUSY_WAIT: Duration = Duration::from_secs(1);
/// Cap on total elapsed time (attempts plus waits) spent retrying `history-read` 503s.
pub(super) const MAX_BUSY_RETRY_WAIT: Duration = Duration::from_secs(30);
/// The least time worth starting another attempt with.
const MIN_ATTEMPT_ALLOWANCE: Duration = Duration::from_secs(1);

/// Whether `error` is the typed transient `history-read` 503 refusal.
pub(super) fn is_history_read_unavailable(error: &ApiClientError) -> bool {
    matches!(
        error,
        ApiClientError::StatusDetail { status, detail }
            if *status == StatusCode::SERVICE_UNAVAILABLE && is_history_read_body(detail)
    )
}

fn is_history_read_body(detail: &str) -> bool {
    serde_json::from_str::<Value>(detail).is_ok_and(|body| {
        body["_tag"] == "ServiceUnavailableError" && body["service"] == "history-read"
    })
}

/// Pure `Duration`-arithmetic state for one call's `history-read` 503 retries.
#[derive(Debug, Default)]
pub(super) struct BusyRetry {
    retries: u32,
    time_spent: Duration,
    diagnostic_printed: bool,
}

impl BusyRetry {
    /// Record one `history-read` 503 that took `waited` to arrive, in a call
    /// whose transport failures have spent `stalled`. Returns the delay before
    /// the next attempt and the allowance that attempt has, or `None` once no
    /// attempt fits (so the caller returns the original 503).
    ///
    /// The delay is never cut to fit: the server refuses a retry inside its
    /// own `Retry-After`, so one that leaves no room for an attempt ends the
    /// call at once.
    pub(super) fn next_attempt(
        &mut self,
        waited: Duration,
        retry_after: Option<Duration>,
        stalled: Duration,
    ) -> Option<(Duration, Duration)> {
        self.time_spent = self.time_spent.saturating_add(waited);
        if self.retries >= MAX_BUSY_RETRIES {
            return None;
        }
        // 1 s doubling to 8 s.
        let backoff = Duration::from_secs(1_u64 << self.retries.min(3));
        let delay = backoff.max(retry_after.unwrap_or(DEFAULT_BUSY_WAIT));
        let allowance = MAX_BUSY_RETRY_WAIT
            .min(MAX_TRANSPORT_STALL_TIME.saturating_sub(stalled))
            .saturating_sub(self.time_spent)
            .checked_sub(delay)
            .filter(|left| *left >= MIN_ATTEMPT_ALLOWANCE)?;
        self.retries = self.retries.saturating_add(1);
        self.time_spent = self.time_spent.saturating_add(delay);
        Some((delay, allowance))
    }

    /// The time this call has spent on busy answers and the waits after them.
    pub(super) const fn time_spent(&self) -> Duration {
        self.time_spent
    }

    pub(super) fn diagnostic_due(&mut self) -> bool {
        !std::mem::replace(&mut self.diagnostic_printed, true)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn refusal(status: StatusCode, service: &str) -> ApiClientError {
        let detail = format!(r#"{{"_tag":"ServiceUnavailableError","service":"{service}"}}"#);
        ApiClientError::StatusDetail { status, detail }
    }

    pub(in crate::api) fn history_read() -> ApiClientError {
        refusal(StatusCode::SERVICE_UNAVAILABLE, "history-read")
    }

    #[test]
    fn every_attempt_and_wait_fits_the_busy_budget() {
        let second = Duration::from_secs(1);
        let mut busy = BusyRetry::default();
        // Half a second each, then the delay, then what is left of 30 s.
        for (delay, left) in [
            (1, 28_500),
            (2, 26_000),
            (4, 21_500),
            (8, 13_000),
            (8, 4_500),
        ] {
            assert_eq!(
                busy.next_attempt(second / 2, Some(second), Duration::ZERO),
                Some((second * delay, Duration::from_millis(left))),
            );
        }
        assert_eq!(busy.next_attempt(second / 2, None, Duration::ZERO), None);

        // Never sent early, and never sent with no time to answer.
        for (waited, retry_after, stalled) in [
            (0, Duration::MAX, 0),
            (0, second * 31, 0),
            (0, second * 30, 0),
            (29, Duration::ZERO, 0),
            (0, second, 149),
        ] {
            let ended = BusyRetry::default().next_attempt(
                second * waited,
                Some(retry_after),
                second * stalled,
            );
            assert_eq!(ended, None, "{waited} {retry_after:?} {stalled}");
        }
        assert_eq!(
            BusyRetry::default().next_attempt(Duration::ZERO, Some(second * 20), Duration::ZERO),
            Some((second * 20, second * 10)),
            "a delay past the backoff is kept whole"
        );
    }

    #[test]
    fn only_typed_history_read_503_is_classified_as_retryable() {
        assert!(is_history_read_unavailable(&history_read()));
        for refused in [
            ApiClientError::Status(StatusCode::SERVICE_UNAVAILABLE),
            ApiClientError::ProviderSetup,
            refusal(StatusCode::SERVICE_UNAVAILABLE, "session-create"),
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "history-read"),
        ] {
            assert!(!is_history_read_unavailable(&refused), "{refused:?}");
        }
    }
}
