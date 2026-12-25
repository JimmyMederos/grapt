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
