//! Sending a read again: which failures buy another attempt, and for how long.
//!
//! Two failures do. A service that is alive but short of a snapshot reader
//! answers `503 history-read`, retried under [`BusyRetry`] and returned as it
//! came once that budget is spent. A service that does not answer is reissued
//! the durable re-reads under [`stall::TransportStreak`] and ends in
//! `TransportStalled`. One call that meets both spends one budget: the time
//! each took is added up against [`stall::MAX_TRANSPORT_STALL_TIME`]. A client
//! that watches a run goes by [`super::observer`] instead.
use std::future::Future;
use std::time::Duration;

use serde::de::DeserializeOwned;
use tokio::time::Instant;

use super::busy::{is_history_read_unavailable, BusyRetry};
use super::{stall, ApiClient, ApiClientError};
use crate::contract::Method;
use crate::transport::WireRequest;

/// One attempt's answer, or its failure with the `Retry-After` it named.
pub(super) type Attempt<R> = Result<R, (ApiClientError, Option<Duration>)>;

impl ApiClient {
    /// Send a read that may answer `503 history-read` while the server's
    /// snapshot readers are busy. Only that typed `503` is retried, after at
    /// least its `Retry-After`, and it is returned as received once the busy
    /// budget is spent. A request that is not a `GET` is sent once, whatever
    /// it answers.
    pub async fn send_wire_retry_busy<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        if request.operation().method() != Method::Get {
            return self.exchange_json(request).await;
        }
        self.retry_busy(|allowance| self.exchange_json_within(request, allowance))
            .await
    }

    /// The durable re-reads the run loop reissues after every advisory end
    /// and every idle tick: the same read is a re-read, never a new effect,
    /// so a transport failure may reissue it under the bounded streak in
    /// [`stall::TransportStreak`], and a `503 history-read` under
    /// [`BusyRetry`]. Admission, replies and prompts are never routed here.
    /// An answer empties the streak, and so does a refusal other than a busy
    /// one: a busy answer keeps what the streak has already spent.
    pub async fn send_wire_resilient<R: DeserializeOwned>(
        &self,
        request: &WireRequest,
    ) -> Result<R, ApiClientError> {
        if self.observer {
            return self
                .retry_observed(|| self.exchange_json_within(request, None))
                .await;
        }
        self.retry_stalled(|allowance| self.exchange_json_within(request, allowance))
            .await
    }

    async fn retry_busy<R, F: Future<Output = Attempt<R>>>(
        &self,
        mut attempt: impl FnMut(Option<Duration>) -> F,
    ) -> Result<R, ApiClientError> {
        let mut busy = BusyRetry::default();
        let mut allowance = None;
        let mut refusal = None;
        loop {
            let start = Instant::now();
            let (error, retry_after) = match attempt(allowance).await {
                Ok(response) => return Ok(response),
                Err(failure) => failure,
            };
            if !is_history_read_unavailable(&error) {
                // A retry is allowed only what the busy budget has left, so
                // one that times out has spent it: the server's own refusal
                // is the answer.
                let timed_out = transport_failure(&error).is_some_and(|(_, timeout, _)| timeout);
                return Err(refusal.filter(|_| timed_out).unwrap_or(error));
            }
            allowance = self
                .wait_out_busy(&mut busy, start.elapsed(), retry_after, Duration::ZERO)
                .await;
            if allowance.is_none() {
                return Err(error);
            }
            refusal = Some(error);
        }
    }

    async fn retry_stalled<R, F: Future<Output = Attempt<R>>>(
        &self,
        mut attempt: impl FnMut(Option<Duration>) -> F,
    ) -> Result<R, ApiClientError> {
        let mut busy = BusyRetry::default();
        // What the busy budget leaves the next attempt; none for an attempt
        // under the whole request allowance.
        let mut clipped: Option<Duration> = None;
        loop {
            // The budget is checked before every whole attempt: a re-read
            // whose full request allowance would cross it is never started,
            // no matter which of the shared re-reads asks for it.
            let spent = {
                let streak = self.streak();
                (clipped.is_none() && !streak.may_reissue(busy.time_spent()))
                    .then(|| (streak.failures(), streak.last_error().map(str::to_owned)))
            };
            if let Some((failures, last)) = spent {
                return Err(ApiClientError::TransportStalled {
                    failures,
                    service: self.endpoint.as_str().to_owned(),
                    last: last.unwrap_or_else(|| "no transport failure was recorded".to_owned()),
                });
            }
            let whole = clipped.is_none();
            let start = Instant::now();
            let (error, retry_after) = match attempt(clipped.take()).await {
                Ok(response) => {
                    self.streak().reset();
                    return Ok(response);
                }
                Err(failure) => failure,
            };
            let waited = start.elapsed();
            if is_history_read_unavailable(&error) {
                let stalled = self.streak().time_spent();
                clipped = self
                    .wait_out_busy(&mut busy, waited, retry_after, stalled)
                    .await;
                if clipped.is_none() {
                    return Err(error);
                }
                continue;
            }
            let Some((last, is_timeout, is_connect)) = transport_failure(&error) else {
                self.streak().reset();
                return Err(error);
            };
            // A connect-kind failure may be the service dying under the
            // embedded product — the child is the only proof of that, and a
            // proven exit ends the run at once — and it buys the
            // budget-clipped backoff. A timeout or a late body failure buys
            // no backoff.
            let refused = is_connect && !is_timeout;
            if refused {
                if let Some(end) = self.service_ended().await {
                    return Err(ApiClientError::EmbeddedServiceExited { end });
                }
            }
            let (backoff, stalled, failures, diagnostic) = {
                let mut streak = self.streak();
                // A clipped attempt that times out waited only its share, so
                // it is charged that and not the whole request allowance.
                let (backoff, exhausted) =
                    streak.record_failure(waited, is_timeout && whole, refused, last.clone());
                // No backoff is slept ahead of an attempt that cannot start.
                let stalled = exhausted || !streak.may_reissue(busy.time_spent());
                (backoff, stalled, streak.failures(), streak.diagnostic_due())
            };
            if stalled {
                return Err(ApiClientError::TransportStalled {
                    failures,
                    service: self.endpoint.as_str().to_owned(),
                    last,
                });
            }
            if diagnostic {
                eprintln!(
                    "grapt: the service at {} is not answering ({last}); retrying the durable reads — the run ends after {} consecutive transport failures or when the stall budget is spent",
                    self.endpoint.as_str(),
                    stall::MAX_CONSECUTIVE_TRANSPORT_FAILURES,
                );
            }
            if !backoff.is_zero() {
                tokio::time::sleep(backoff).await;
            }
        }
    }

    /// Wait before a busy read is sent again, saying so once a call. Returns
    /// the next attempt's allowance, or `None` when no attempt fits.
    async fn wait_out_busy(
        &self,
        busy: &mut BusyRetry,
        waited: Duration,
        retry_after: Option<Duration>,
        stalled: Duration,
    ) -> Option<Duration> {
        let (delay, allowance) = busy.next_attempt(waited, retry_after, stalled)?;
        if busy.diagnostic_due() {
            eprintln!(
                "grapt: the service at {} is busy (history-read); retrying the read after {}s",
                self.endpoint.as_str(),
                delay.as_secs(),
            );
        }
        tokio::time::sleep(delay).await;
        Some(allowance)
    }

    pub(super) fn streak(&self) -> std::sync::MutexGuard<'_, stall::TransportStreak> {
        self.streak
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A failure the same read may be reissued after, as its description and
/// whether it was a timeout or a failure to connect.
pub(super) fn transport_failure(error: &ApiClientError) -> Option<(String, bool, bool)> {
    match error {
        ApiClientError::Transport(failure) => Some((
            failure.to_string(),
            failure.is_timeout(),
            failure.is_connect(),
        )),
        ApiClientError::Local(
            local @ (grapt_api::LocalError::TimedOut
            | grapt_api::LocalError::Dropped
            | grapt_api::LocalError::Failed(_)
            | grapt_api::LocalError::StreamFailed(_)
            | grapt_api::LocalError::Releasing),
        ) => Some((
            local.to_string(),
            *local == grapt_api::LocalError::TimedOut,
            false,
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::busy::tests::history_read;
    use super::super::busy::MAX_BUSY_RETRY_WAIT;
    use super::super::{ClientEndpoint, REQUEST_ALLOWANCE};
    use super::*;

    fn client() -> Result<ApiClient, ApiClientError> {
        let endpoint = ClientEndpoint::attributed_loopback("http://127.0.0.1:9")?;
        ApiClient::loopback(endpoint, None, 1_024, REQUEST_ALLOWANCE, REQUEST_ALLOWANCE)
    }

    /// An attempt no service answers, or one a busy service refuses.
    async fn attempt(silent: bool, allowance: Option<Duration>) -> Attempt<()> {
        if !silent {
            return Err((history_read(), Some(Duration::from_secs(1))));
        }
        tokio::time::sleep(allowance.unwrap_or(REQUEST_ALLOWANCE)).await;
        Err((ApiClientError::Local(grapt_api::LocalError::TimedOut), None))
    }

    #[tokio::test(start_paused = true)]
    async fn no_mix_of_timeouts_and_busy_answers_outlives_the_stall_budget(
    ) -> Result<(), ApiClientError> {
        const ALTERNATING: u32 = 0b01_0101_0101;
        for pattern in 0..1_u32 << 10 {
            let (client, mut sent) = (client()?, 0);
            let started = Instant::now();
            let ended = client
                .retry_stalled(|allowance| {
                    let silent = pattern >> (sent % 10) & 1 == 1;
                    sent += 1;
                    attempt(silent, allowance)
                })
                .await;
            let elapsed = started.elapsed();
            // One tick of slack: the paused clock rounds each sleep up.
            let bound = stall::MAX_TRANSPORT_STALL_TIME + Duration::from_secs(1);
            assert!(elapsed <= bound, "{pattern:010b} took {elapsed:?}");
            let stalled = matches!(ended, Err(ApiClientError::TransportStalled { .. }));
            assert!(stalled || pattern != ALTERNATING, "{ended:?}");
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_busy_read_ends_in_its_own_refusal_within_the_busy_budget(
    ) -> Result<(), ApiClientError> {
        // Busy throughout, then busy once and silent after it.
        for (silent_after, attempts) in [(u32::MAX, 6), (1, 2)] {
            let (client, mut sent) = (client()?, 0);
            let started = Instant::now();
            let ended = client
                .retry_busy(|allowance| {
                    sent += 1;
                    attempt(sent > silent_after, allowance)
                })
                .await;
            let elapsed = started.elapsed();
            let slack = Duration::from_millis(50);
            assert!(elapsed <= MAX_BUSY_RETRY_WAIT + slack, "{elapsed:?}");
            assert_eq!(sent, attempts);
            assert!(ended.is_err_and(|error| is_history_read_unavailable(&error)));
        }
        Ok(())
    }
}
