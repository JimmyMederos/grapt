//! The client reaches a service in this process with no socket: requests,
//! their headers and refusals, and the event stream with its cancellation.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use grapt_api::auth::{AuthenticationPolicyVersion, SubjectId};
use grapt_api::auth_basic::BasicAuthVerifier;
use grapt_api::directory::{MaxPrincipalMappings, SeatDirectoryEntry, SeatPrincipalDirectory};
use grapt_api::router::{ApiRouterBuilder, MaxRouterModules, RouteMethod, RoutePath};
use grapt_api::wire::ServerConnectedEvent;
use grapt_api::{
    register_dogfood_event_route, AuthenticatedApiService, DogfoodEvent, DogfoodEventHub,
    LocalHost, MaxRequestBodyBytes, SeatTrustBoundary, SseLimitValues, SseLimits, WireId,
};
use grapt_cli::{run_with_cancellation, BoundedOutput, OutputMode};
use grapt_cli::{ApiClient, ApiClientError, CliLimits, RunError, Runner, SessionSelector};
use grapt_client::http::BasicCredential;
use grapt_types::{ClockAuthority, DeterministicAuthorities, IdAuthority, IdToken, Timestamp};
use http::header::HeaderMap;
use http::StatusCode;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SESSION: &str = r#"{"data":{"id":"ses_a","projectID":"prj_a","cost":0.0,"tokens":{"input":0.0,"output":0.0,"reasoning":0.0,"cache":{"read":0.0,"write":0.0}},"time":{"created":1.0,"updated":1.0},"title":"t","location":{"directory":"/w"}}}"#;
/// How long `/api/stall` holds the host's runtime thread.
const STALL: Duration = Duration::from_millis(150);
const PROVIDER_SETUP: &str = r#"{"_tag":"ServiceUnavailableError","service":"provider-setup"}"#;

#[derive(Debug)]
struct FixedClock;

impl ClockAuthority for FixedClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(1_700_000_000_000)
    }
}

#[derive(Debug)]
struct FixedIds;

impl IdAuthority for FixedIds {
    fn mint(&self) -> IdToken {
        IdToken::new("in-process-fixed-id").unwrap_or_else(|| panic!("fixture id"))
    }
}

struct Hosted {
    host: LocalHost,
    hub: Arc<DogfoodEventHub>,
    /// Session lists the service began, and those whose task was aborted.
    entered: Arc<AtomicUsize>,
    aborted: Arc<AtomicUsize>,
    /// Requests the JSON `/api/event` began.
    opened: Arc<AtomicUsize>,
}

/// Counts once when the route's task holding it is gone.
struct CountOnDrop(Arc<AtomicUsize>);

impl Drop for CountOnDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

fn hosted() -> Result<Hosted, Box<dyn std::error::Error>> {
    hosted_with(true)
}

/// One seat's credential boundary, and a hub that admits one stream.
fn ingress() -> Result<(SeatTrustBoundary, Arc<DogfoodEventHub>), Box<dyn std::error::Error>> {
    let authorities = DeterministicAuthorities::new(&FixedClock, &FixedIds);
    let directory = SeatPrincipalDirectory::configure(
        vec![SeatDirectoryEntry::new(
            SubjectId::try_new("alpha")?,
            grapt_types::SeatRecipientId::try_new("seat-alpha")?,
        )],
        MaxPrincipalMappings::try_new(4)?,
        &authorities,
    )?;
    let boundary = SeatTrustBoundary::with_injected_basic_verifier(
        AuthenticationPolicyVersion::try_new("basic-auth-policy-v1")?,
        directory,
        BasicAuthVerifier::new("alpha", "zephyr").map_err(|e| format!("{e:?}"))?,
    );
    let production = SseLimits::production()?;
    let hub = Arc::new(DogfoodEventHub::try_new(
        SseLimits::try_new(SseLimitValues {
            subscribers: 1,
            pending_events: production.pending_events(),
            event_bytes: production.event_bytes(),
            frame_bytes: production.frame_bytes(),
        })?,
        ServerConnectedEvent::new(WireId::parse("evt_hello".to_owned()).ok_or("hello id")?),
    )?);
    Ok((boundary, hub))
}

/// A service whose hub admits ONE stream: the active Sessions, a Session
/// create that answers only a request stating a headless launch, a Session
/// list that never answers, a project list refused for provider setup, and
/// the event route, or an `/api/event` answering JSON when `events` is false,
/// and a route that blocks the host's only runtime thread for a while.
fn hosted_with(events: bool) -> Result<Hosted, Box<dyn std::error::Error>> {
    let (boundary, hub) = ingress()?;
    let mut builder = ApiRouterBuilder::new(MaxRouterModules::try_new(8)?);
    builder.register(
        RouteMethod::Get,
        RoutePath::try_new("/api/session/active")?,
        || async { r#"{"data":{"ses_live":{"type":"running"}}}"# },
    )?;
    builder.register(
        RouteMethod::Post,
        RoutePath::try_new("/api/session")?,
        |headers: HeaderMap| async move {
            let launch = headers.get("x-grapt-launch").and_then(|v| v.to_str().ok());
            if launch == Some("headless") {
                (StatusCode::OK, SESSION)
            } else {
                (StatusCode::BAD_REQUEST, "no launch mode")
            }
        },
    )?;
    builder.register(
        RouteMethod::Get,
        RoutePath::try_new("/api/project")?,
        || async { (StatusCode::SERVICE_UNAVAILABLE, PROVIDER_SETUP) },
    )?;
    let entered = Arc::new(AtomicUsize::new(0));
    let aborted = Arc::new(AtomicUsize::new(0));
    let (began, gone) = (Arc::clone(&entered), Arc::clone(&aborted));
    builder.register(
        RouteMethod::Get,
        RoutePath::try_new("/api/session")?,
        move || {
            let (began, gone) = (Arc::clone(&began), Arc::clone(&gone));
            async move {
                began.fetch_add(1, Ordering::AcqRel);
                let _held = CountOnDrop(gone);
                std::future::pending::<String>().await
            }
        },
    )?;
    builder.register(
        RouteMethod::Get,
        RoutePath::try_new("/api/stall")?,
        || async {
            std::thread::sleep(STALL);
            "stalled"
        },
    )?;
    let opened = Arc::new(AtomicUsize::new(0));
    if events {
        register_dogfood_event_route(&mut builder, Arc::clone(&hub))?;
    } else {
        let began = Arc::clone(&opened);
        builder.register(
            RouteMethod::Get,
            RoutePath::try_new("/api/event")?,
            move || {
                began.fetch_add(1, Ordering::AcqRel);
                async { r#"{"data":[]}"# }
            },
        )?;
    }
    let service = AuthenticatedApiService::new(
        builder.seal(),
        Arc::new(boundary),
        MaxRequestBodyBytes::try_new(4_096)?,
    );
    Ok(Hosted {
        host: LocalHost::start(service)?,
        hub,
        entered,
        aborted,
        opened,
    })
}

fn client(host: &LocalHost, secret: &str) -> Result<ApiClient, Box<dyn std::error::Error>> {
    let credential = BasicCredential::new("alpha", secret)?;
    Ok(ApiClient::in_process(
        host.clone(),
        credential,
        CliLimits::production(),
    )?)
}

fn publish(hub: &DogfoodEventHub, id: &str) -> TestResult {
    let id = WireId::parse(id.to_owned()).ok_or("event id")?;
    hub.publish(&DogfoodEvent::ServerConnected(ServerConnectedEvent::new(
        id,
    )))?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_carry_their_credential_headers_and_refusals_in_process() -> TestResult {
    let hosted = hosted()?;
    let host = &hosted.host;
    let accepted = client(host, "zephyr")?;
    assert!(accepted.session_active(&"ses_live".parse()?).await?);
    assert!(!accepted.session_active(&"ses_other".parse()?).await?);
    // The launch header reaches the service: it answers only when stated.
    accepted.create_session().await?;
    assert!(matches!(
        accepted.projects().await,
        Err(ApiClientError::ProviderSetup)
    ));
    let refused = client(host, "wrong")?
        .session_active(&"ses_live".parse()?)
        .await;
    assert!(
        matches!(
            refused,
            Err(ApiClientError::Status(StatusCode::UNAUTHORIZED)
                | ApiClientError::StatusDetail {
                    status: StatusCode::UNAUTHORIZED,
                    ..
                })
        ),
        "{refused:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_event_stream_delivers_and_its_drop_frees_the_only_slot() -> TestResult {
    let hosted = hosted()?;
    let (host, hub) = (&hosted.host, &hosted.hub);
    let client = client(host, "zephyr")?;
    let mut events = client.events().await?;
    tokio::time::timeout(Duration::from_secs(5), events.next()).await??;
    publish(hub, "evt_live")?;
    tokio::time::timeout(Duration::from_secs(5), events.next()).await??;

    // Dropping the stream ends it with nothing published to wake its
    // reader: the hub's only slot takes the next subscription.
    drop(events);
    let mut reopened = None;
    for _ in 0..500 {
        if let Ok(stream) = client.events().await {
            reopened = Some(stream);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut reopened = reopened.ok_or("the dropped stream kept the only slot")?;
    tokio::time::timeout(Duration::from_secs(5), reopened.next()).await??;
    Ok(())
}

/// Until `done`, within a bounded number of short waits.
async fn until(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..500 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_run_refuses_a_service_that_ends_with_this_process() -> TestResult {
    let hosted = hosted()?;
    let runner = Runner::new(client(&hosted.host, "zephyr")?);
    let mut output = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Json,
        CliLimits::production(),
    );
    let started = runner
        .start_background(
            SessionSelector::Id {
                session: "ses_a".parse()?,
                project: None,
            },
            "hello".into(),
            &mut output,
        )
        .await;
    assert!(
        matches!(started, Err(RunError::Execution(_))),
        "{started:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_stream_expires_across_short_polls_and_frees_its_slot_at_once() -> TestResult {
    let hosted = hosted()?;
    let idle = Duration::from_millis(400);
    let client = ApiClient::in_process_allowance(
        hosted.host.clone(),
        BasicCredential::new("alpha", "zephyr")?,
        CliLimits::production(),
        Duration::from_secs(5),
        idle,
    )?;
    let mut events = client.events().await?;
    tokio::time::timeout(Duration::from_secs(5), events.next()).await??;
    // Each short poll is dropped unanswered; none restarts the allowance.
    let began = tokio::time::Instant::now();
    let expired = loop {
        match tokio::time::timeout(Duration::from_millis(50), events.next()).await {
            Err(_) if began.elapsed() < Duration::from_secs(5) => {}
            Err(_) => return Err("the idle stream never expired".into()),
            Ok(result) => break result,
        }
    };
    assert!(
        matches!(expired, Err(ApiClientError::Local(_))),
        "{expired:?}"
    );
    assert!(
        began.elapsed() < idle * 3,
        "expired after {:?}",
        began.elapsed()
    );
    // The expired stream already let go of the hub's only slot.
    let mut rebound = client.events().await?;
    tokio::time::timeout(Duration::from_secs(5), rebound.next()).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_success_that_is_not_an_event_stream_is_refused_and_released() -> TestResult {
    let hosted = hosted_with(false)?;
    let client = client(&hosted.host, "zephyr")?;
    for _ in 0..2 {
        // A stream still held would make the second open wait, then fail
        // as still releasing, rather than refuse the media type at once.
        let refused = tokio::time::timeout(Duration::from_secs(5), client.events()).await?;
        assert!(
            matches!(refused, Err(ApiClientError::EventContentType)),
            "{refused:?}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_call_never_starts_or_is_aborted_and_a_dropped_open_holds_nothing() -> TestResult
{
    let hosted = hosted()?;
    let client = client(&hosted.host, "zephyr")?;
    // Never polled, never handed to the service.
    drop(client.sessions());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(hosted.entered.load(Ordering::Acquire), 0);
    // Dropped while the route runs, its task is aborted.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), client.sessions())
            .await
            .is_err()
    );
    assert!(until(|| hosted.entered.load(Ordering::Acquire) == 1).await);
    assert!(
        until(|| hosted.aborted.load(Ordering::Acquire) == 1).await,
        "the dropped call's route kept running"
    );
    // An open dropped at any point leaves the only slot free.
    for wait in [0, 1, 5, 20] {
        let _ = tokio::time::timeout(Duration::from_millis(wait), client.events()).await;
    }
    let mut events = tokio::time::timeout(Duration::from_secs(5), client.events()).await??;
    tokio::time::timeout(Duration::from_secs(5), events.next()).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_dropped_before_its_route_runs_never_reaches_it() -> TestResult {
    let hosted = hosted_with(false)?;
    let client = client(&hosted.host, "zephyr")?;
    let stall = grapt_api::LocalRequest::new("GET", "/api/stall")
        .header("authorization", "Basic YWxwaGE6emVwaHly");
    // With the host's only runtime thread held, an open is handed over but
    // cannot run before it is dropped.
    let _stalled = hosted.host.start_exchange(stall, 64)?;
    tokio::time::sleep(STALL / 5).await;
    let _ = tokio::time::timeout(STALL / 5, client.events()).await;
    tokio::time::sleep(STALL * 2).await;
    assert_eq!(
        hosted.opened.load(Ordering::Acquire),
        0,
        "a dropped open still reached its route"
    );
    let next = tokio::time::timeout(Duration::from_secs(5), client.events()).await?;
    assert!(
        matches!(next, Err(ApiClientError::EventContentType)),
        "{next:?}"
    );
    assert_eq!(hosted.opened.load(Ordering::Acquire), 1);
    Ok(())
}

/// A service on this runtime that runs one turn. Its first `silent` activity
/// reads are never answered, and the turn has ended once `ends` is set.
fn one_turn(
    silent: usize,
    ends: bool,
) -> Result<AuthenticatedApiService, Box<dyn std::error::Error>> {
    use super::history_read_retry::{DONE, PROMPT};
    let (boundary, hub) = ingress()?;
    let mut builder = ApiRouterBuilder::new(MaxRouterModules::try_new(8)?);
    for (method, path, body) in [
        (RouteMethod::Post, "prompt", PROMPT),
        (RouteMethod::Get, "message", DONE),
        (
            RouteMethod::Get,
            "permission",
            r#"{"data":[],"hasMore":false}"#,
        ),
    ] {
        let path = RoutePath::try_new(format!("/api/session/ses_a/{path}"))?;
        builder.register(method, path, move || async move { body })?;
    }
    let asked = Arc::new(AtomicUsize::new(0));
    builder.register(
        RouteMethod::Get,
        RoutePath::try_new("/api/session/active")?,
        move || {
            let ordinal = asked.fetch_add(1, Ordering::AcqRel);
            async move {
                if ordinal < silent {
                    std::future::pending::<()>().await;
                }
                if ends {
                    r#"{"data":{}}"#
                } else {
                    r#"{"data":{"ses_a":{"type":"running"}}}"#
                }
            }
        },
    )?;
    register_dogfood_event_route(&mut builder, hub)?;
    Ok(AuthenticatedApiService::new(
        builder.seal(),
        Arc::new(boundary),
        MaxRequestBodyBytes::try_new(4_096)?,
    ))
}

async fn run_turn(
    service: AuthenticatedApiService,
) -> Result<Result<grapt_cli::RunReceipt, RunError>, Box<dyn std::error::Error>> {
    let host = LocalHost::on(service, tokio::runtime::Handle::current());
    let limits = CliLimits::production();
    let selector = SessionSelector::Id {
        session: "ses_a".parse()?,
        project: None,
    };
    let (result, _output) = run_with_cancellation(
        Runner::new(client(&host, "zephyr")?),
        selector,
        "hello".to_owned(),
        BoundedOutput::new(Vec::new(), Vec::new(), OutputMode::Jsonl, limits),
        std::future::pending(),
    )
    .await;
    Ok(result)
}

/// Seven whole request allowances of silence from a host that is running.
#[tokio::test(start_paused = true)]
async fn a_run_outlasts_a_live_host_that_is_slow_to_answer() -> TestResult {
    let began = tokio::time::Instant::now();
    let receipt = run_turn(one_turn(7, true)?).await??;
    assert_eq!(receipt.exit, grapt_cli::ExitClass::Success);
    assert!(began.elapsed() > Duration::from_secs(7 * 30));
    Ok(())
}

/// A host that ends under a run is not waited for, whether it still answers
/// reads or refuses them.
#[tokio::test(start_paused = true)]
async fn a_run_ends_soon_after_its_host_does() -> TestResult {
    let ends: [fn(&AuthenticatedApiService); 2] = [
        |service| service.note_local_end("the prompt driver ended"),
        AuthenticatedApiService::refuse_local,
    ];
    for end in ends {
        let service = one_turn(0, false)?;
        let host = service.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            end(&host);
        });
        let began = tokio::time::Instant::now();
        let ended = run_turn(service).await?;
        assert!(
            matches!(
                ended,
                Err(RunError::Api(ApiClientError::EmbeddedServiceExited { .. }))
            ),
            "{ended:?}"
        );
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
    }
    Ok(())
}
