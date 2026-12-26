//! In-process requests through `call_local`: no socket, and the same
//! credential ingress, body bound and routes as the host, `/api/event`
//! positions and resume included.
use super::*;
use core::pin::Pin;
use std::future::poll_fn;

use axum::body::Bytes;
use axum::http::{Request, Response};
use std::sync::atomic::{AtomicUsize, Ordering};

use grapt_api::wire::{
    register_claude_plugin_route, ApplicationFuture, BoundedString, ClaudePluginApplicationPort,
    ClaudePluginRequestDto, ClaudePluginResponseDto, InvalidRequestErrorDto,
    ProjectCurrentLocationQueryDto, ServerConnectedEvent,
};
use grapt_api::{
    register_dogfood_event_route, DogfoodEvent, DogfoodEventHub, LocalBody, SealedPrincipal,
    SseLimits, WireId,
};
use hyper::body::Body as _;

const VALID: &str = "Basic YWxwaGE6emVwaHly";

fn body_bound() -> grapt_api::MaxRequestBodyBytes {
    admitted(grapt_api::MaxRequestBodyBytes::try_new(64), "body bound")
}

fn request(method: &str, uri: &str, authorization: Option<&str>, body: &[u8]) -> Request<Bytes> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(value) = authorization {
        builder = builder.header("authorization", value);
    }
    admitted(builder.body(Bytes::copy_from_slice(body)), "request")
}

async fn frame(body: &mut LocalBody) -> Option<String> {
    let next = poll_fn(|context| Pin::new(&mut *body).poll_frame(context));
    match tokio::time::timeout(Duration::from_secs(5), next).await {
        Ok(Some(Ok(frame))) => frame
            .into_data()
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
        Ok(Some(Err(error))) => panic!("the local body failed: {error}"),
        Ok(None) => None,
        Err(_) => panic!("no frame arrived within the bound"),
    }
}

async fn text(response: Response<LocalBody>) -> String {
    let mut body = response.into_body();
    let mut text = String::new();
    while let Some(frame) = frame(&mut body).await {
        text.push_str(&frame);
    }
    text
}

fn echo_service() -> AuthenticatedApiService {
    let mut builder = ApiRouterBuilder::new(admitted(MaxRouterModules::try_new(4), "modules"));
    admitted(
        builder.register(
            RouteMethod::Post,
            admitted(RoutePath::try_new("/echo"), "route path"),
            |body: Bytes| async move { body },
        ),
        "route registration",
    );
    AuthenticatedApiService::new(builder.seal(), Arc::new(boundary()), body_bound())
}

#[tokio::test]
async fn a_local_request_reaches_its_route_only_with_a_valid_credential() {
    let limits = limits_with(64, 8192, Duration::from_secs(5));
    let accepted = accepting_service(&limits)
        .call_local(request("GET", "/witness", Some(VALID), b""))
        .await;
    assert_eq!(accepted.status(), 200);
    assert_eq!(text(accepted).await, "authenticated");
    // The refusing route panics if invoked, so a 401 here also proves the
    // route never ran.
    let refusing = refusing_service(&limits);
    for authorization in [None, Some("Basic YWxwaGE6d3Jvbmc="), Some("Bearer token")] {
        let response = refusing
            .call_local(request("GET", "/witness", authorization, b""))
            .await;
        assert_eq!(response.status(), 401, "{authorization:?}");
    }
}

#[tokio::test]
async fn a_local_body_round_trips_and_keeps_the_body_bound() {
    let service = echo_service();
    let json = br#"{"text":"hello","n":1}"#;
    let echoed = service
        .call_local(request("POST", "/echo", Some(VALID), json))
        .await;
    assert_eq!(echoed.status(), 200);
    assert_eq!(text(echoed).await.as_bytes(), json);
    let oversized = service
        .call_local(request("POST", "/echo", Some(VALID), &[b'x'; 65]))
        .await;
    assert_eq!(oversized.status(), 413);
}

/// Counts installs: the plugin route serves only callers on this machine.
#[derive(Debug, Default)]
struct Installer(AtomicUsize);

impl ClaudePluginApplicationPort for Installer {
    fn install(
        &self,
        _: SealedPrincipal,
        _: ProjectCurrentLocationQueryDto,
        _: ClaudePluginRequestDto,
    ) -> ApplicationFuture<ClaudePluginResponseDto, InvalidRequestErrorDto> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Ok(ClaudePluginResponseDto {
                message: admitted(BoundedString::try_new("installed"), "message"),
            })
        })
    }
}

#[tokio::test]
async fn a_local_caller_reaches_routes_reserved_for_this_machine() {
    let installer = Arc::new(Installer::default());
    let mut builder = ApiRouterBuilder::new(admitted(MaxRouterModules::try_new(4), "modules"));
    admitted(
        register_claude_plugin_route(&mut builder, installer.clone()),
        "plugin route",
    );
    let service = AuthenticatedApiService::new(builder.seal(), Arc::new(boundary()), body_bound());
    let install = br#"{"action":"install","plugin":"review@team"}"#;
    let refused = service
        .call_local(request("POST", "/api/plugin/claude", None, install))
        .await;
    assert_eq!(refused.status(), 401);
    let installed = service
        .call_local(request("POST", "/api/plugin/claude", Some(VALID), install))
        .await;
    assert_eq!(installed.status(), 200);
    assert_eq!(installer.0.load(Ordering::SeqCst), 1);
}

fn event(id: &str) -> DogfoodEvent {
    let id = WireId::parse(id.to_owned()).unwrap_or_else(|| panic!("event id {id}"));
    DogfoodEvent::ServerConnected(ServerConnectedEvent::new(id))
}

fn event_service() -> (AuthenticatedApiService, Arc<DogfoodEventHub>) {
    let limits = admitted(SseLimits::production(), "SSE limits");
    let hello = WireId::parse("evt_local_hello".to_owned()).unwrap_or_else(|| panic!("hello id"));
    let hub = Arc::new(admitted(
        DogfoodEventHub::try_new(limits, ServerConnectedEvent::new(hello)),
        "event hub",
    ));
    let mut builder = ApiRouterBuilder::new(admitted(MaxRouterModules::try_new(4), "modules"));
    admitted(
        register_dogfood_event_route(&mut builder, Arc::clone(&hub)),
        "event route",
    );
    let service = AuthenticatedApiService::new(builder.seal(), Arc::new(boundary()), body_bound());
    (service, hub)
}

/// Frames until one carries `marker`, returned with the frames before it.
async fn until(body: &mut LocalBody, marker: &str) -> Vec<String> {
    let mut seen = Vec::new();
    while let Some(frame) = frame(body).await {
        let found = frame.contains(marker);
        seen.push(frame);
        if found {
            return seen;
        }
    }
    panic!("the stream ended before {marker}: {seen:?}")
}

#[tokio::test]
async fn the_local_event_stream_positions_and_resumes_like_the_wire() {
    let (service, hub) = event_service();
    let refused = service
        .call_local(request("GET", "/api/event?positions=1", None, b""))
        .await;
    assert_eq!(refused.status(), 401);

    let live = service
        .call_local(request("GET", "/api/event?positions=1", Some(VALID), b""))
        .await;
    assert_eq!(live.status(), 200);
    assert_eq!(
        live.headers()
            .get("content-type")
            .map(|value| value.as_bytes()),
        Some(b"text/event-stream".as_slice())
    );
    let mut live = live.into_body();
    until(&mut live, "evt_local_hello").await;
    admitted(hub.publish(&event("evt_local_first")), "first publish");
    admitted(hub.publish(&event("evt_local_second")), "second publish");
    let first = until(&mut live, "evt_local_first").await;
    let first = first.last().map(String::as_str).unwrap_or_default();
    let position = first
        .strip_prefix("id: ")
        .and_then(|rest| rest.split('\n').next())
        .unwrap_or_else(|| panic!("a positions frame carries its id: {first:?}"));
    until(&mut live, "evt_local_second").await;

    // Resuming after the first event replays exactly what followed it.
    let mut resumed = request("GET", "/api/event?positions=1", Some(VALID), b"");
    resumed.headers_mut().insert(
        "last-event-id",
        admitted(position.parse(), "resume position"),
    );
    let resumed = service.call_local(resumed).await;
    assert_eq!(resumed.status(), 200);
    let replayed = until(&mut resumed.into_body(), "evt_local_second").await;
    assert!(
        replayed
            .iter()
            .all(|frame| !frame.contains("evt_local_first")),
        "the resume replayed the event it resumed after: {replayed:?}"
    );
}

fn stalling_service() -> AuthenticatedApiService {
    let mut builder = ApiRouterBuilder::new(admitted(MaxRouterModules::try_new(4), "modules"));
    for (path, failing) in [("/stall", false), ("/fail", true)] {
        admitted(
            builder.register(
                RouteMethod::Get,
                admitted(RoutePath::try_new(path), "route path"),
                move || async move {
                    if !failing {
                        std::future::pending::<()>().await;
                    }
                    (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "failed")
                },
            ),
            "route registration",
        );
    }
    AuthenticatedApiService::new(builder.seal(), Arc::new(boundary()), body_bound())
}

fn local(target: &str) -> grapt_api::LocalRequest {
    grapt_api::LocalRequest::new("GET", target).header("authorization", VALID)
}

#[test]
fn a_blocking_caller_gets_every_status_and_a_stalled_call_is_abandoned() {
    let host = admitted(
        grapt_api::LocalHost::start(stalling_service()),
        "local host",
    );
    let stalled = host.exchange(local("/stall"), 1_024, Duration::from_millis(50));
    assert_eq!(stalled, Err(grapt_api::LocalError::TimedOut));
    // The abandoned call holds nothing: the next one is answered in full.
    let failed = admitted(
        host.exchange(local("/fail"), 1_024, Duration::from_secs(5)),
        "failing route",
    );
    assert_eq!((failed.status, failed.body), (500, b"failed".to_vec()));
    let bounded = host.exchange(local("/fail"), 3, Duration::from_secs(5));
    assert_eq!(
        bounded,
        Err(grapt_api::LocalError::TooLarge {
            bound: 3,
            status: 500
        })
    );
}

/// A refusal body: `prefix`, then one that never ends or fails.
struct RefusalBody {
    prefix: Option<Bytes>,
    fails: bool,
}

impl hyper::body::Body for RefusalBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, std::io::Error>>> {
        if let Some(prefix) = self.prefix.take() {
            return std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(prefix))));
        }
        if self.fails {
            return std::task::Poll::Ready(Some(Err(std::io::Error::other("body failed"))));
        }
        std::task::Poll::Pending
    }
}

/// Refusals past the error bound, cut short, or never ending, and a success
/// that never ends.
fn refusing_bodies_service() -> AuthenticatedApiService {
    let mut builder = ApiRouterBuilder::new(admitted(MaxRouterModules::try_new(8), "modules"));
    for (path, prefix, fails, status) in [
        ("/oversized", 9_000, false, 502),
        ("/cut", 10, true, 502),
        ("/endless", 10, false, 502),
        ("/endless-success", 10, false, 200),
    ] {
        admitted(
            builder.register(
                RouteMethod::Get,
                admitted(RoutePath::try_new(path), "route path"),
                move || async move {
                    let body = RefusalBody {
                        prefix: Some(Bytes::from(vec![b'x'; prefix])),
                        fails,
                    };
                    let status = admitted(axum::http::StatusCode::from_u16(status), "status");
                    (status, axum::body::Body::new(body))
                },
            ),
            "route registration",
        );
    }
    AuthenticatedApiService::new(builder.seal(), Arc::new(boundary()), body_bound())
}

#[tokio::test]
async fn an_awaited_refusal_keeps_its_status_whatever_its_body_does() {
    let host = admitted(
        grapt_api::LocalHost::start(refusing_bodies_service()),
        "local host",
    );
    let bounds = grapt_api::ReplyBounds {
        success: 1 << 20,
        refusal: 8_192,
    };
    let allowance = Duration::from_millis(300);
    // Refused at the error bound, long before the success bound or the
    // allowance: an endless body past it is never buffered.
    let oversized = host
        .send(local("/oversized"), bounds, Duration::from_secs(5))
        .await;
    assert_eq!(
        oversized,
        Err(grapt_api::LocalError::TooLarge {
            bound: 8_192,
            status: 502
        })
    );
    for target in ["/cut", "/endless"] {
        let unread = host.send(local(target), bounds, allowance).await;
        assert!(
            matches!(
                unread,
                Err(grapt_api::LocalError::RefusalUnread { status: 502, .. })
            ),
            "{target}: {unread:?}"
        );
    }
    let error = host.send(local("/cut"), bounds, allowance).await.err();
    let mut cause = error.as_ref().map(|error| error as &dyn std::error::Error);
    assert_eq!(
        cause.map(ToString::to_string).as_deref(),
        Some("the local response with status 502 could not be read: the local response body failed: body failed")
    );
    while let Some(error) = cause {
        if error.downcast_ref::<std::io::Error>().is_some() {
            break;
        }
        cause = error.source();
    }
    assert!(
        cause.is_some(),
        "the refusal did not keep the actual body I/O failure"
    );
    let stalled = host
        .send(local("/endless-success"), bounds, allowance)
        .await;
    assert_eq!(stalled, Err(grapt_api::LocalError::TimedOut));
}

#[tokio::test]
async fn a_blocking_call_from_inside_a_runtime_is_refused() {
    let host = grapt_api::LocalHost::on(stalling_service(), tokio::runtime::Handle::current());
    let refused = host.exchange(local("/fail"), 1_024, Duration::from_secs(5));
    assert_eq!(refused, Err(grapt_api::LocalError::InsideRuntime));
}

#[test]
fn a_local_request_never_renders_a_header_value_query_or_body() {
    let request = local("/fail?code=FIXTURE_CODE")
        .header("cookie", "session=FIXTURE_COOKIE")
        .header("x-api-key", "FIXTURE_KEY")
        .header(
            "content-type",
            "application/json; profile=FIXTURE_PARAMETER",
        )
        .body(b"FIXTURE_BODY".to_vec());
    let rendered = format!("{request:?}");
    for secret in [
        "YWxwaGE6emVwaHly",
        "FIXTURE_COOKIE",
        "FIXTURE_KEY",
        "FIXTURE_CODE",
        "FIXTURE_PARAMETER",
        "FIXTURE_BODY",
    ] {
        assert!(!rendered.contains(secret), "{rendered}");
    }
    assert!(rendered.contains("/fail?<redacted>"), "{rendered}");
    assert!(rendered.contains("content-type"), "{rendered}");
}

#[test]
fn dropping_a_host_returns_while_a_route_blocks_its_thread() {
    let (entered, entry) = std::sync::mpsc::sync_channel(1);
    let mut builder = ApiRouterBuilder::new(admitted(MaxRouterModules::try_new(4), "modules"));
    admitted(
        builder.register(
            RouteMethod::Get,
            admitted(RoutePath::try_new("/block"), "route path"),
            move || {
                let entered = entered.clone();
                async move {
                    let _ = entered.try_send(());
                    std::thread::sleep(Duration::from_secs(6));
                    "late"
                }
            },
        ),
        "route registration",
    );
    let service = AuthenticatedApiService::new(builder.seal(), Arc::new(boundary()), body_bound());
    let host = admitted(grapt_api::LocalHost::start(service), "local host");
    let pending = admitted(host.start_exchange(local("/block"), 1_024), "blocking call");
    admitted(entry.recv_timeout(Duration::from_secs(5)), "route entry");
    let began = tokio::time::Instant::now();
    drop(pending);
    drop(host);
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "dropping the host waited for the blocked route"
    );
}

#[test]
fn a_stream_is_refused_an_unbounded_capacity_and_takes_an_unbounded_allowance() {
    let (service, _hub) = event_service();
    let host = admitted(grapt_api::LocalHost::start(service), "local host");
    let refused = host.open_stream(
        local("/api/event?positions=1"),
        Duration::from_secs(5),
        core::num::NonZeroUsize::MAX,
    );
    assert!(
        matches!(refused, Err(grapt_api::LocalError::Invalid(_))),
        "{refused:?}"
    );
    // An allowance too long to add to the clock is unbounded, not a panic.
    let capacity = core::num::NonZeroUsize::MIN;
    let opened = host.open_stream(local("/api/event?positions=1"), Duration::MAX, capacity);
    match admitted(opened, "event stream") {
        grapt_api::LocalOpen::Stream(stream) => {
            assert!(stream.close(Duration::MAX), "the stream outlived close");
        }
        grapt_api::LocalOpen::Refused(status) => panic!("the stream was refused with {status}"),
    }
}

#[tokio::test]
async fn quitting_a_scoped_host_releases_stalled_routes_before_local_close(
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_api::{LocalError, LocalHost};
    let (entered, mut started) = tokio::sync::mpsc::channel(2);
    let mut builder = ApiRouterBuilder::new(admitted(MaxRouterModules::try_new(4), "modules"));
    admitted(
        builder.register(
            RouteMethod::Get,
            admitted(RoutePath::try_new("/wait"), "route path"),
            move || {
                let entered = entered.clone();
                async move {
                    let _ = entered.send(()).await;
                    std::future::pending::<&'static str>().await
                }
            },
        ),
        "route registration",
    );
    let service = AuthenticatedApiService::new(builder.seal(), Arc::new(boundary()), body_bound());
    let host = LocalHost::scoped(service.clone(), tokio::runtime::Handle::current());
    let peer = host.clone();
    let mut call = peer.start_exchange(local("/wait"), 1024)?;
    let mut stream = peer.start_stream(local("/wait"), core::num::NonZeroUsize::MIN)?;
    let bound = Duration::from_secs(2);
    for _ in 0..2 {
        assert_eq!(tokio::time::timeout(bound, started.recv()).await?, Some(()));
    }
    // Keep both callers alive, as a terminal's detached connection workers can be.
    host.cancel_routes();
    assert!(matches!(
        peer.start_exchange(local("/wait"), 1024),
        Err(LocalError::Dropped)
    ));
    tokio::time::timeout(bound, service.close_local()).await?;
    assert_eq!(call.try_take(), Some(Err(LocalError::Dropped)));
    assert!(matches!(stream.try_open(), Some(Err(LocalError::Dropped))));
    Ok(())
}
