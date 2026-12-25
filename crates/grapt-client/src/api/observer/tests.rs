use std::pin::Pin;
use std::process::ExitStatus;
use std::sync::Arc;

use super::super::busy::tests::history_read;
use super::super::{stall, ClientEndpoint, OwnedService, REQUEST_ALLOWANCE};
use super::*;

/// A service process that is running, or that has exited.
struct Child(Option<ExitStatus>);

impl OwnedService for Child {
    fn exited(&self) -> Pin<Box<dyn Future<Output = Option<ExitStatus>> + Send + '_>> {
        Box::pin(std::future::ready(self.0))
    }
}

fn observer(owned: Option<&Arc<dyn OwnedService>>) -> Result<ApiClient, ApiClientError> {
    let endpoint = ClientEndpoint::attributed_loopback("http://127.0.0.1:9")?;
    let client = ApiClient::loopback(endpoint, None, 1_024, REQUEST_ALLOWANCE, REQUEST_ALLOWANCE)?;
    let client = match owned {
        Some(service) => client.owning(Arc::clone(service)),
        None => client,
    };
    // As a run's own task holds it: a view of the child, never a share in it.
    Ok(client.without_owned_service().observing())
}

async fn busy() -> Attempt<()> {
    Err((history_read(), Some(Duration::from_secs(1))))
}

async fn silent() -> Attempt<()> {
    tokio::time::sleep(REQUEST_ALLOWANCE).await;
    Err((ApiClientError::Local(grapt_api::LocalError::TimedOut), None))
}

async fn cut() -> Attempt<()> {
    Err((ApiClientError::Local(grapt_api::LocalError::Dropped), None))
}

#[test]
fn the_wait_backs_off_to_its_cap_and_ends_at_the_ceiling() {
    let mut wait = ObserverWait::default();
    let second = Duration::from_secs(1);
    for seconds in [1, 2, 4, 8, 10, 10] {
        assert_eq!(
            wait.next_delay(second, Some(second)),
            Some(second * seconds)
        );
    }
    // The service's own delay is never cut short.
    assert_eq!(
        wait.next_delay(second, Some(second * 20)),
        Some(second * 20)
    );
    while wait.next_delay(second, None).is_some() {}
    assert!(wait.spent <= MAX_OBSERVER_WAIT + second * 2, "{wait:?}");
    assert!(wait.spent + MAX_BACKOFF > MAX_OBSERVER_WAIT, "{wait:?}");
}

#[tokio::test(start_paused = true)]
async fn a_live_service_outlasts_every_short_budget() -> Result<(), ApiClientError> {
    let running: Arc<dyn OwnedService> = Arc::new(Child(None));
    // Unowned, a busy answer is the only proof of life; owned, silence is slow.
    for (owned, mixed) in [(None, false), (Some(&running), true)] {
        let (client, mut sent) = (observer(owned)?, 0_u32);
        let started = Instant::now();
        client
            .retry_observed(|| {
                sent += 1;
                let sent = sent;
                async move {
                    match sent {
                        20.. => Ok(()),
                        _ if mixed && sent % 2 == 0 => silent().await,
                        _ => busy().await,
                    }
                }
            })
            .await?;
        assert!(started.elapsed() > stall::MAX_TRANSPORT_STALL_TIME);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_live_service_that_never_answers_ends_the_wait() -> Result<(), ApiClientError> {
    let client = observer(None)?;
    let started = Instant::now();
    let ended = client.retry_observed(busy).await;
    assert!(ended.is_err_and(|error| is_history_read_unavailable(&error)));
    assert!(started.elapsed() <= MAX_OBSERVER_WAIT + Duration::from_secs(1));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_lost_service_ends_the_wait_fast() -> Result<(), ApiClientError> {
    let exited: Arc<dyn OwnedService> = Arc::new(Child(Some(ExitStatus::default())));
    let started = Instant::now();
    let ended = observer(Some(&exited))?.retry_observed(cut).await;
    assert!(
        matches!(ended, Err(ApiClientError::EmbeddedServiceExited { .. })),
        "{ended:?}"
    );
    assert_eq!(
        started.elapsed(),
        Duration::ZERO,
        "a proven end is not retried"
    );

    // Nobody can prove an unowned service gone: a few failures presume it.
    let cut_off = observer(None)?.retry_observed(cut).await;
    assert!(started.elapsed() < Duration::from_secs(30));
    let silence = observer(None)?.retry_observed(silent).await;
    assert!(started.elapsed() < stall::MAX_TRANSPORT_STALL_TIME + Duration::from_secs(30));
    for ended in [cut_off, silence] {
        assert!(
            matches!(ended, Err(ApiClientError::TransportStalled { .. })),
            "{ended:?}"
        );
    }
    Ok(())
}

#[test]
fn next_delay_requires_headroom_and_rejects_max_retry_after() {
    let mut fresh = ObserverWait::default();
    assert_eq!(fresh.next_delay(Duration::ZERO, Some(Duration::MAX)), None);
    assert_eq!(
        fresh.next_delay(Duration::ZERO, Some(MAX_OBSERVER_WAIT)),
        None
    );
    assert_eq!(
        fresh.next_delay(
            Duration::ZERO,
            Some(MAX_OBSERVER_WAIT - Duration::from_secs(1))
        ),
        Some(MAX_OBSERVER_WAIT - Duration::from_secs(1))
    );
    assert_eq!(fresh.next_delay(Duration::ZERO, None), None);
}

#[tokio::test(start_paused = true)]
async fn mixed_timeouts_and_busy_answers_cannot_exceed_the_observer_ceiling(
) -> Result<(), ApiClientError> {
    let (client, mut sent) = (observer(None)?, 0_u32);
    let started = Instant::now();
    let ended = client
        .retry_observed(|| {
            sent += 1;
            let is_busy = sent % 5 == 0;
            async move {
                if is_busy {
                    busy().await
                } else {
                    silent().await
                }
            }
        })
        .await;
    assert!(ended.is_err(), "mixed failures must exhaust observer wait");
    assert!(
        started.elapsed() <= MAX_OBSERVER_WAIT + REQUEST_ALLOWANCE,
        "elapsed={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn long_retry_after_still_notices_a_dead_owned_service_within_one_slice(
) -> Result<(), ApiClientError> {
    struct FlipChild(std::sync::OnceLock<ExitStatus>);
    impl OwnedService for FlipChild {
        fn exited(&self) -> Pin<Box<dyn Future<Output = Option<ExitStatus>> + Send + '_>> {
            Box::pin(std::future::ready(self.0.get().copied()))
        }
    }
    let child = Arc::new(FlipChild(std::sync::OnceLock::new()));
    let owned: Arc<dyn OwnedService> = child.clone();
    let client = observer(Some(&owned))?;
    let killer = tokio::spawn({
        let child = child.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = child.0.set(ExitStatus::default());
        }
    });
    let started = Instant::now();
    let ended = client
        .retry_observed(|| async { Err::<(), _>((history_read(), Some(Duration::from_secs(890)))) })
        .await;
    let _ = killer.await;
    assert!(
        matches!(ended, Err(ApiClientError::EmbeddedServiceExited { .. })),
        "{ended:?}"
    );
    assert!(
        started.elapsed() <= MAX_BACKOFF + Duration::from_secs(1),
        "elapsed={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn reply_observed_only_treats_409_as_success_after_an_in_flight_failure(
) -> Result<(), ApiClientError> {
    use crate::http::{TransportFailure, TransportStage};
    use crate::transport::TransportError;

    let connect_refused = || {
        ApiClientError::Transport(TransportFailure::new(
            "reply".to_owned(),
            TransportStage::Connect,
            TransportError::Unavailable {
                reason: "connection refused".to_owned(),
            },
        ))
    };
    let (client, mut attempt) = (observer(None)?, 0_u32);
    let refused = client
        .reply_observed_with(|| {
            attempt += 1;
            let n = attempt;
            async move {
                if n == 1 {
                    Err(connect_refused())
                } else {
                    Err(ApiClientError::Status(StatusCode::CONFLICT))
                }
            }
        })
        .await;
    assert!(
        matches!(refused, Err(ApiClientError::Status(StatusCode::CONFLICT))),
        "{refused:?}"
    );

    let (client, mut attempt) = (observer(None)?, 0_u32);
    client
        .reply_observed_with(|| {
            attempt += 1;
            let n = attempt;
            async move {
                if n == 1 {
                    Err(ApiClientError::Local(grapt_api::LocalError::TimedOut))
                } else {
                    Err(ApiClientError::Status(StatusCode::CONFLICT))
                }
            }
        })
        .await?;
    Ok(())
}
