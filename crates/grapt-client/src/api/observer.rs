//! How long the client that watches a run keeps asking its service.
//!
//! An observer watches work it does not own. A service that is only slow, or
//! too busy for a read, says nothing about that work, and giving up on the
//! read would end a healthy run. Each failed attempt is therefore judged by
//! what it proves:
//!
//! - The service ended: its owner says so, and the run ends at once.
//! - The service is alive: it answered `503 history-read`, or it was slow
//!   while its owner finds it running. The attempt is sent again after a
//!   backoff, for up to [`MAX_OBSERVER_WAIT`] without one answer.
//! - Neither: a refused connection, a cut answer, or silence from a service
//!   nobody here owns. It is counted on [`super::stall::TransportStreak`], which ends
//!   the run after a few in a row.
//!
//! Any other refusal is the service's answer and is returned as it came.
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use http::StatusCode;
use tokio::time::Instant;

use super::busy::is_history_read_unavailable;
use super::reread::{transport_failure, Attempt};
use super::{ApiClient, ApiClientError, Backend, ServiceEnd};
use crate::transport::WireRequest;

/// The longest an observer goes without one answer from a service that is
/// known to be alive. It costs a waiting run nothing, and ending the run
/// loses all its work, so it only keeps a wedged service from holding the
/// run forever.
pub const MAX_OBSERVER_WAIT: Duration = Duration::from_secs(15 * 60);
/// The longest pause between two attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(10);
/// How often a wait that goes on says so again.
const NOTICE_INTERVAL: Duration = Duration::from_secs(60);

/// Pure `Duration`-arithmetic state for one call's wait on a live service.
#[derive(Debug, Default)]
struct ObserverWait {
    retries: u32,
    spent: Duration,
    noticed: Option<Duration>,
}

impl ObserverWait {
    /// Record an attempt that took `waited`. Returns the pause before the next
    /// one: 1 s doubling to [`MAX_BACKOFF`], and never less than the service's
    /// own `Retry-After`. `None` once the pause would pass the whole wait.
    fn next_delay(&mut self, waited: Duration, retry_after: Option<Duration>) -> Option<Duration> {
        self.spent = self.spent.saturating_add(waited);
        let delay = Duration::from_secs(1_u64 << self.retries.min(4))
            .min(MAX_BACKOFF)
            .max(retry_after.unwrap_or_default());
        let spent = self.spent.saturating_add(delay);
        if spent > MAX_OBSERVER_WAIT {
            return None;
        }
        self.retries = self.retries.saturating_add(1);
        self.spent = spent;
        Some(delay)
    }

    /// Whether to report the wait now: at its start, then once an interval.
    fn notice_due(&mut self) -> bool {
        let due = self
            .noticed
            .is_none_or(|last| self.spent.saturating_sub(last) >= NOTICE_INTERVAL);
        if due {
            self.noticed = Some(self.spent);
        }
        due
    }
}

impl ApiClient {
    /// This client for a task that watches a run: its durable re-reads, event
    /// subscriptions and permission replies outlast a service that is alive
    /// but slow or busy. Work a person waits on, such as a cancellation, keeps
    /// the short budgets of the client this was made from.
    pub fn observing(&self) -> Self {
        Self {
            observer: true,
            ..self.clone()
        }
    }

    /// How the service this client's owner runs ended, once it has. `None`
    /// while it runs, and for a service nobody here owns.
    pub async fn service_ended(&self) -> Option<ServiceEnd> {
        if let Backend::InProcess(local) = &self.backend {
            return local.ended().map(ServiceEnd::Stopped);
        }
        let watched = self.watched.as_ref()?.upgrade()?;
        watched.exited().await.map(ServiceEnd::Exited)
    }

    /// Whether [`Self::service_ended`] can tell a slow service from a lost one.
    fn sees_service(&self) -> bool {
        matches!(self.backend, Backend::InProcess(_))
            || self
                .watched
                .as_ref()
                .is_some_and(|watched| watched.strong_count() > 0)
    }

    /// Send `attempt` again until it is answered, refused for good, or the
    /// service is found or presumed gone. It must be safe to send twice.
    pub(super) async fn retry_observed<R, F: Future<Output = Attempt<R>>>(
        &self,
        mut attempt: impl FnMut() -> F,
    ) -> Result<R, ApiClientError> {
        let mut wait = ObserverWait::default();
        loop {
            let started = Instant::now();
            let (error, retry_after) = match attempt().await {
                Ok(answer) => {
                    self.streak().reset();
                    return Ok(answer);
                }
                Err(failure) => failure,
            };
            let waited = started.elapsed();
            let busy = is_history_read_unavailable(&error);
            let failure = transport_failure(&error);
            if !busy && failure.is_none() && !unavailable(&error) {
                self.streak().reset();
                return Err(error);
            }
            if let Some(end) = self.service_ended().await {
                return Err(ApiClientError::EmbeddedServiceExited { end });
            }
            let timed_out = failure
                .as_ref()
                .is_some_and(|(_, is_timeout, _)| *is_timeout);
            let delay = if busy || (timed_out && self.sees_service()) {
                self.streak().reset();
                match wait.next_delay(waited, retry_after) {
                    Some(delay) => delay,
                    None => return Err(error),
                }
            } else {
                let last = failure.map_or_else(|| error.to_string(), |(last, _, _)| last);
                let (delay, stalled, failures) = {
                    let mut streak = self.streak();
                    let (delay, exhausted) =
                        streak.record_failure(waited, timed_out, !timed_out, last.clone());
                    let stalled = exhausted || !streak.may_reissue(Duration::ZERO);
                    (delay, stalled, streak.failures())
                };
                if stalled && error.refused_status().is_some() {
                    return Err(error);
                }
                if stalled {
                    return Err(ApiClientError::TransportStalled {
                        failures,
                        service: self.endpoint.as_str().to_owned(),
                        last,
                    });
                }
                delay
            };
            if wait.notice_due() {
                let state = if busy {
                    "busy (history-read)".to_owned()
                } else {
                    format!("not answering ({error})")
                };
                eprintln!(
                    "grapt: the service at {} is {state}; the run goes on, asking again after {}s",
                    self.endpoint.as_str(),
                    delay.as_secs(),
                );
            }
            tokio::time::sleep(delay).await;
        }
    }

    /// Settle one permission request as an observer. The service settles a
    /// request once, so a reply whose answer was lost is sent again, and a
    /// conflict after that is this client's own earlier reply.
    pub(super) async fn reply_observed(&self, request: &WireRequest) -> Result<(), ApiClientError> {
        let unanswered = &AtomicBool::new(false);
        self.retry_observed(|| async move {
            let Err(error) = self.send_wire_empty(request).await else {
                return Ok(());
            };
            match error.refused_status() {
                Some(StatusCode::CONFLICT) if unanswered.load(Ordering::Relaxed) => return Ok(()),
                // Refused before anything was written.
                Some(StatusCode::SERVICE_UNAVAILABLE) => {}
                _ => unanswered.store(true, Ordering::Relaxed),
            }
            Err((error, None))
        })
        .await
    }
}

/// A refusal that came from an overloaded service, or from a proxy in front of
/// it, without naming a wait: the same request may be answered in a moment.
fn unavailable(error: &ApiClientError) -> bool {
    matches!(
        error.refused_status(),
        Some(
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
        )
    )
}

#[cfg(test)]
mod tests;
