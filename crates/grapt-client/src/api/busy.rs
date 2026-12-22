//! Bounded retry policy for transient `503 ServiceUnavailableError` (`history-read`) responses.
//!
//! A busy `history-read` response means the server is alive and asked the caller
//! to retry after a short delay (`Retry-After: 1`). It is intentionally kept
//! separate from [`super::stall::TransportStreak`]: exhausting busy retries
//! returns the original `503` refusal rather than [`ApiClientError::TransportStalled`],
//! so callers like ACP do not misread a busy server as departed.

use std::time::Duration;

use http::StatusCode;
use serde_json::Value;

use super::ApiClientError;

/// Maximum retry attempts after an initial `history-read` 503.
pub const MAX_BUSY_RETRIES: u32 = 5;
/// Minimum delay between busy retries, matching the server's `Retry-After: 1`.
pub const DEFAULT_BUSY_WAIT: Duration = Duration::from_secs(1);
/// Cap on a single retry delay so a large or hostile `Retry-After` cannot stall indefinitely.
pub const MAX_BUSY_BACKOFF: Duration = Duration::from_secs(8);
/// Cap on total elapsed time (attempts plus waits) spent retrying `history-read` 503s.
pub const MAX_BUSY_RETRY_WAIT: Duration = Duration::from_secs(30);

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
    /// Record one `history-read` 503 after `waited` and return the delay to
    /// sleep before the next attempt, or `None` once the count or wait budget
    /// is spent (so the caller returns the original 503).
    pub(super) fn next_delay(
        &mut self,
        waited: Duration,
        retry_after: Option<Duration>,
    ) -> Option<Duration> {
        self.time_spent = self
            .time_spent
            .saturating_add(waited.min(MAX_BUSY_RETRY_WAIT));
        if self.retries >= MAX_BUSY_RETRIES {
            return None;
        }
        let hint = retry_after
            .unwrap_or(DEFAULT_BUSY_WAIT)
            .clamp(DEFAULT_BUSY_WAIT, MAX_BUSY_BACKOFF);
        let backoff = Duration::from_secs(1u64 << self.retries.min(3)).min(MAX_BUSY_BACKOFF);
        let desired = backoff.max(hint);
        let remaining = MAX_BUSY_RETRY_WAIT.saturating_sub(self.time_spent);
        if remaining < hint {
            return None;
        }
        let delay = desired.min(remaining);
        self.retries = self.retries.saturating_add(1);
        self.time_spent = self.time_spent.saturating_add(delay);
        Some(delay)
    }

    pub(super) fn diagnostic_due(&mut self) -> bool {
        if self.diagnostic_printed {
            return false;
        }
        self.diagnostic_printed = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_one_backs_off_and_stops_at_bound() {
        let mut busy = BusyRetry::default();
        let expected = [1_u64, 2, 4, 8, 8];
        for seconds in expected {
            assert_eq!(
                busy.next_delay(Duration::from_millis(500), Some(Duration::from_secs(1))),
                Some(Duration::from_secs(seconds)),
            );
        }
        assert_eq!(
            busy.next_delay(Duration::from_millis(500), Some(Duration::from_secs(1))),
            None
        );
    }

    #[test]
    fn larger_retry_after_is_honored_before_backoff_catches_up() {
        let mut busy = BusyRetry::default();
        assert_eq!(
            busy.next_delay(Duration::ZERO, Some(Duration::from_secs(3))),
            Some(Duration::from_secs(3)),
        );
        assert_eq!(
            busy.next_delay(Duration::ZERO, Some(Duration::from_secs(3))),
            Some(Duration::from_secs(3)),
        );
        assert_eq!(
            busy.next_delay(Duration::ZERO, Some(Duration::from_secs(3))),
            Some(Duration::from_secs(4)),
        );
        assert_eq!(
            busy.next_delay(Duration::ZERO, Some(Duration::from_secs(3))),
            Some(Duration::from_secs(8)),
        );
        assert_eq!(
            busy.next_delay(Duration::ZERO, Some(Duration::from_secs(3))),
            Some(Duration::from_secs(8)),
        );
        assert_eq!(
            busy.next_delay(Duration::ZERO, Some(Duration::from_secs(3))),
            None
        );
    }

    #[test]
    fn missing_or_zero_retry_after_still_waits_at_least_default_then_backs_off() {
        let mut busy = BusyRetry::default();
        assert_eq!(
            busy.next_delay(Duration::ZERO, None),
            Some(DEFAULT_BUSY_WAIT)
        );
        assert_eq!(
            busy.next_delay(Duration::ZERO, Some(Duration::ZERO)),
            Some(Duration::from_secs(2)),
        );
    }

    #[test]
    fn hostile_retry_after_is_clamped_within_total_wait_budget() {
        let mut busy = BusyRetry::default();
        let mut total = Duration::ZERO;
        while let Some(delay) = busy.next_delay(Duration::ZERO, Some(Duration::from_secs(999_999)))
        {
            assert!(delay <= MAX_BUSY_BACKOFF);
            total += delay;
        }
        assert!(total <= MAX_BUSY_RETRY_WAIT);
        assert_eq!(total, Duration::from_secs(24));
    }

    #[test]
    fn only_typed_history_read_503_is_classified_as_retryable() {
        let history_read = ApiClientError::StatusDetail {
            status: StatusCode::SERVICE_UNAVAILABLE,
            detail: r#"{"_tag":"ServiceUnavailableError","message":"service unavailable","service":"history-read"}"#.to_owned(),
        };
        assert!(is_history_read_unavailable(&history_read));

        for non_retryable in [
            ApiClientError::Status(StatusCode::SERVICE_UNAVAILABLE),
            ApiClientError::ProviderSetup,
            ApiClientError::StatusDetail {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: r#"{"_tag":"ServiceUnavailableError","message":"service unavailable","service":"provider-setup"}"#.to_owned(),
            },
            ApiClientError::StatusDetail {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: r#"{"_tag":"ServiceUnavailableError","message":"service unavailable","service":"session-create"}"#.to_owned(),
            },
            ApiClientError::StatusDetail {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: r#"{"error":"busy"}"#.to_owned(),
            },
            ApiClientError::StatusDetail {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                detail: r#"{"_tag":"ServiceUnavailableError","message":"service unavailable","service":"history-read"}"#.to_owned(),
            },
        ] {
            assert!(
                !is_history_read_unavailable(&non_retryable),
                "must not retry {non_retryable:?}"
            );
        }
    }
}
