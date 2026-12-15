//! `LocalConnection` against a real authenticated service in this process:
//! the credential ingress, bounded request and response bodies, and the
//! `/api/event` stream with its positions, resume and cleanup.
use std::error::Error;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Duration;

use grapt_api::auth::AuthenticationPolicyVersion;
use grapt_api::auth_basic::BasicAuthVerifier;
use grapt_api::directory::{MaxPrincipalMappings, SeatDirectoryEntry, SeatPrincipalDirectory};
use grapt_api::router::{ApiRouterBuilder, MaxRouterModules, RouteMethod, RoutePath};
use grapt_api::wire::ServerConnectedEvent;
use grapt_api::{
    register_dogfood_event_route, AuthenticatedApiService, DogfoodEvent, DogfoodEventHub,
    LocalHost, MaxRequestBodyBytes, SeatTrustBoundary, SseLimitValues, SseLimits, WireId,
};
use grapt_client::bounds::Bounds;
use grapt_client::connection::{Connection, ResumeToken};
use grapt_client::contract::{CatalogOperation, Operation, SessionOperation};
use grapt_client::http::{BasicCredential, HttpConnection};
use grapt_client::local::LocalConnection;
use grapt_client::transport::{
    FramePoll, ResponseFramingError, Transport, TransportError, WireRequest,
};
use grapt_types::{ClockAuthority, DeterministicAuthorities, IdAuthority, IdToken, Timestamp};

type TestResult = Result<(), Box<dyn Error>>;

/// How long the busy route holds the host's only thread.
const BUSY: Duration = Duration::from_secs(2);

/// How long the stuck route holds it: past a subscribe's allowance.
const STUCK: Duration = Duration::from_secs(6);

type Fixture = (LocalHost, Arc<DogfoodEventHub>, Receiver<()>);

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
        IdToken::new("local-connection-fixed-id").unwrap_or_else(|| panic!("fixture id"))
    }
}

fn boundary() -> Result<SeatTrustBoundary, Box<dyn Error>> {
    let authorities = DeterministicAuthorities::new(&FixedClock, &FixedIds);
    let entry = SeatDirectoryEntry::new(
        grapt_api::auth::SubjectId::try_new("alpha")?,
        grapt_types::SeatRecipientId::try_new("seat-alpha")?,
    );
    let directory = SeatPrincipalDirectory::configure(
        vec![entry],
        MaxPrincipalMappings::try_new(4)?,
        &authorities,
    )?;
    Ok(SeatTrustBoundary::with_injected_basic_verifier(
        AuthenticationPolicyVersion::try_new("basic-auth-policy-v1")?,
        directory,
        BasicAuthVerifier::new("alpha", "zephyr").map_err(|error| format!("{error:?}"))?,
    ))
}

fn event(id: &str) -> Result<DogfoodEvent, Box<dyn Error>> {
    let id = WireId::parse(id.to_owned()).ok_or("event id")?;
    Ok(DogfoodEvent::ServerConnected(ServerConnectedEvent::new(id)))
}

/// A service with a JSON read, a body echo, a read that never answers, reads
/// that hold the host's thread for [`BUSY`] and [`STUCK`], telling the
/// returned receiver once they have, and the event route, whose hub admits
/// `subscribers` streams.
fn host_with(subscribers: usize) -> Result<Fixture, Box<dyn Error>> {
    let hello = WireId::parse("evt_local_hello".to_owned()).ok_or("hello id")?;
    let production = SseLimits::production()?;
    let limits = SseLimits::try_new(SseLimitValues {
        subscribers,
        pending_events: production.pending_events(),
        event_bytes: production.event_bytes(),
        frame_bytes: production.frame_bytes(),
    })?;
    let hub = Arc::new(DogfoodEventHub::try_new(
        limits,
        ServerConnectedEvent::new(hello),
    )?);
    let mut builder = ApiRouterBuilder::new(MaxRouterModules::try_new(8)?);
    builder.register(
        RouteMethod::Get,
        RoutePath::try_new("/api/project/current")?,
        || async { r#"{"project":"fixture"}"#.repeat(4) },
    )?;
    builder.register(
        RouteMethod::Post,
        RoutePath::try_new("/api/session")?,
        |body: String| async move { body },
    )?;
    builder.register(
        RouteMethod::Get,
        RoutePath::try_new("/api/provider")?,
        std::future::pending::<String>,
    )?;
    let (entered, entry) = std::sync::mpsc::sync_channel(8);
    for (path, hold) in [("/api/health", BUSY), ("/api/agent", STUCK)] {
        let entered = entered.clone();
        builder.register(RouteMethod::Get, RoutePath::try_new(path)?, move || {
            let entered = entered.clone();
            async move {
                let _ = entered.try_send(());
                std::thread::sleep(hold);
                String::new()
            }
        })?;
    }
    register_dogfood_event_route(&mut builder, Arc::clone(&hub))?;
    let service = AuthenticatedApiService::new(
        builder.seal(),
        Arc::new(boundary()?),
        MaxRequestBodyBytes::try_new(64)?,
    );
    Ok((LocalHost::start(service)?, hub, entry))
}

/// Occupy the host's only thread with `operation`'s route until it returns.
fn occupy(lanes: &mut LocalConnection, entered: &Receiver<()>, operation: Operation) -> TestResult {
    lanes.begin_read(&WireRequest::new(operation, None, None)?)?;
    entered.recv_timeout(Duration::from_secs(5))?;
    Ok(())
}

fn host() -> Result<Fixture, Box<dyn Error>> {
    host_with(SseLimits::production()?.subscribers())
}

fn connection(host: &LocalHost, secret: &str) -> Result<LocalConnection, Box<dyn Error>> {
    let credential = BasicCredential::new("alpha", secret)?;
    Ok(LocalConnection::new(
        host.clone(),
        credential,
        Bounds::PRODUCTION,
    ))
}

/// The next frame that is not `Idle`, within a bounded number of polls.
fn next(connection: &mut LocalConnection) -> Result<FramePoll, Box<dyn Error>> {
    for _ in 0..5_000 {
        match connection.poll_frame()? {
            FramePoll::Idle => std::thread::sleep(Duration::from_millis(1)),
            frame => return Ok(frame),
        }
    }
    Err("no frame arrived within the bound".into())
}

/// Positioned frames up to the one whose data carries `marker`.
fn until(
    connection: &mut LocalConnection,
    marker: &str,
) -> Result<Vec<(String, String)>, Box<dyn Error>> {
    let mut seen = Vec::new();
    loop {
        match next(connection)? {
            FramePoll::Positioned { id, data } => {
                let found = data.contains(marker);
                seen.push((id, data));
                if found {
                    return Ok(seen);
                }
            }
            other => return Err(format!("{other:?} before {marker}: {seen:?}").into()),
        }
    }
}

#[test]
fn requests_pass_the_credential_ingress_and_both_body_bounds() -> TestResult {
    let (host, _hub, _) = host()?;
    let read = WireRequest::new(
        Operation::Catalog(CatalogOperation::ProjectCurrent),
        None,
        None,
    )?;
    let mut accepted = connection(&host, "zephyr")?;
    let answer = accepted.call(&read)?;
    assert_eq!(answer.status, 200);
    assert_eq!(
        answer.body,
        r#"{"project":"fixture"}"#.repeat(4).into_bytes()
    );
    assert_eq!(connection(&host, "wrong")?.call(&read)?.status, 401);

    let create = WireRequest::new(Operation::Session(SessionOperation::Create), None, None)?;
    let echoed = accepted.call(&create.clone().with_body(br#"{"title":"t"}"#.to_vec()))?;
    assert_eq!(
        (echoed.status, echoed.body),
        (200, br#"{"title":"t"}"#.to_vec())
    );
    assert_eq!(
        accepted.call(&create.with_body(vec![b'x'; 65]))?.status,
        413
    );

    let mut bounds = Bounds::PRODUCTION;
    bounds.max_response_bytes = 16;
    let credential = BasicCredential::new("alpha", "zephyr")?;
    let mut small = LocalConnection::new(host.clone(), credential, bounds);
    assert_eq!(
        small.call(&read),
        Err(TransportError::ResponseTooLarge { bound: 16 })
    );
    Ok(())
}

#[test]
fn a_refused_subscribe_is_reported_rather_than_read_as_closed() -> TestResult {
    let (host, _hub, _) = host()?;
    let mut refused = connection(&host, "wrong")?;
    refused.resubscribe();
    assert!(!refused.subscribed());
    assert_eq!(
        refused.poll_frame(),
        Err(TransportError::Status { status: 401 })
    );
    Ok(())
}

#[test]
fn the_stream_resumes_after_its_position_and_ends_when_retired() -> TestResult {
    let (host, hub, _) = host()?;
    let mut live = connection(&host, "zephyr")?;
    live.resubscribe();
    assert!(live.subscribed());
    until(&mut live, "evt_local_hello")?;
    hub.publish(&event("evt_local_first")?)?;
    hub.publish(&event("evt_local_second")?)?;
    let first = until(&mut live, "evt_local_first")?;
    let (position, _) = first.last().ok_or("no positioned frame")?.clone();
    until(&mut live, "evt_local_second")?;

    let binding = live
        .stream_binding()
        .ok_or("an open stream has a binding")?;
    live.resume_from(Some(ResumeToken {
        id: position,
        binding,
    }));
    live.retire_stream();
    live.resubscribe();
    let replayed = until(&mut live, "evt_local_second")?;
    assert!(
        replayed
            .iter()
            .all(|(_, data)| !data.contains("evt_local_first")),
        "the resume replayed the event it resumed after: {replayed:?}"
    );

    // Retiring drops the route's stream: publishing soon reaches nobody.
    live.retire_stream();
    let mut delivered = usize::MAX;
    for _ in 0..5_000 {
        delivered = hub.publish(&event("evt_local_after")?)?.delivered;
        if delivered == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(delivered, 0, "a retired stream still had a subscriber");
    Ok(())
}

#[test]
fn a_one_slot_hub_takes_every_replacement_stream() -> TestResult {
    let (host, _hub, _) = host_with(1)?;
    let mut live = connection(&host, "zephyr")?;
    live.resubscribe();
    until(&mut live, "evt_local_hello")?;
    for _ in 0..8 {
        // The old stream lets go of the only slot before the next is opened.
        live.retire_stream();
        live.resubscribe();
        assert!(live.subscribed(), "the replacement was refused");
        until(&mut live, "evt_local_hello")?;
    }
    Ok(())
}

#[test]
fn background_requests_answer_by_polling_and_cancel_without_waiting() -> TestResult {
    let (host, _hub, _) = host()?;
    let mut lanes = connection(&host, "zephyr")?;
    let read = WireRequest::new(
        Operation::Catalog(CatalogOperation::ProjectCurrent),
        None,
        None,
    )?;
    assert_eq!(lanes.begin_read(&read)?, None);
    let mut answer = None;
    for _ in 0..5_000 {
        answer = lanes.poll_read()?;
        if answer.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(answer.map(|answer| answer.status), Some(200));

    // A request that never answers stays pending, and cancelling it returns
    // at once and leaves the lane empty.
    let stalled = WireRequest::new(
        Operation::Catalog(CatalogOperation::ProviderList),
        None,
        None,
    )?;
    assert_eq!(lanes.begin_operator(&stalled)?, None);
    lanes.operator_human_wait(true);
    assert_eq!(lanes.poll_operator(), Ok(None));
    lanes.cancel_operator();
    assert_eq!(lanes.poll_operator(), Err(TransportError::NotConnected));
    assert_eq!(lanes.begin_read(&stalled)?, None);
    let _ = lanes.begin_reconnect()?;
    assert_eq!(lanes.poll_read(), Err(TransportError::NotConnected));
    Ok(())
}

#[test]
fn a_reconnect_never_waits_for_the_host_and_completes_by_polling() -> TestResult {
    let (host, _hub, entered) = host_with(1)?;
    let mut live = connection(&host, "zephyr")?;
    live.resubscribe();
    until(&mut live, "evt_local_hello")?;
    // The old stream cannot be let go of while the host's thread is held.
    occupy(&mut live, &entered, Operation::HealthGet)?;
    let began = tokio::time::Instant::now();
    assert_eq!(live.begin_reconnect()?, None);
    assert!(began.elapsed() < BUSY / 2, "beginning a reconnect waited");
    let mut reconnected = None;
    for _ in 0..10_000 {
        reconnected = live.poll_reconnect()?;
        if reconnected.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(reconnected, Some(true));
    until(&mut live, "evt_local_hello")?;
    Ok(())
}

#[test]
fn a_fresh_connection_never_races_a_dropped_connections_stream() -> TestResult {
    let (host, _hub, entered) = host_with(1)?;
    let mut first = connection(&host, "zephyr")?;
    first.resubscribe();
    until(&mut first, "evt_local_hello")?;
    occupy(
        &mut first,
        &entered,
        Operation::Catalog(CatalogOperation::AgentList),
    )?;
    drop(first);
    // The dropped stream outlasts a subscribe's allowance: refused, not raced.
    let mut fresh = connection(&host, "zephyr")?;
    fresh.resubscribe();
    assert!(!fresh.subscribed(), "the fresh stream raced the held one");
    // Once it is let go of, the next subscribe opens, and the refusal it
    // answered is never reported.
    fresh.resubscribe();
    assert!(fresh.subscribed(), "the released slot was refused");
    until(&mut fresh, "evt_local_hello")?;
    Ok(())
}

#[test]
fn an_opener_queued_before_a_stream_ends_waits_for_its_release() -> TestResult {
    let (host, _hub, entered) = host_with(1)?;
    let mut old = connection(&host, "zephyr")?;
    old.resubscribe();
    until(&mut old, "evt_local_hello")?;
    let mut busy = connection(&host, "zephyr")?;
    occupy(&mut busy, &entered, Operation::HealthGet)?;
    // The replacement's opener is queued behind the held thread; the old
    // stream ends after it was queued, and its abort is handled after it.
    let mut replacement = connection(&host, "zephyr")?;
    assert_eq!(replacement.begin_reconnect()?, None);
    drop(old);
    let mut reconnected = None;
    for _ in 0..10_000 {
        reconnected = replacement.poll_reconnect()?;
        if reconnected.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(reconnected, Some(true));
    until(&mut replacement, "evt_local_hello")?;
    Ok(())
}

#[test]
fn a_truncated_bad_gateway_reply_keeps_the_framing_cause() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let mut client = HttpConnection::attach(
        listener.local_addr()?,
        BasicCredential::new("alpha", "zephyr")?,
        Bounds::PRODUCTION,
    );
    let request = WireRequest::new(Operation::Catalog(CatalogOperation::ModelList), None, None)?;
    let server = std::thread::spawn(move || -> io::Result<()> {
        let (mut socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        socket.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut head = Vec::new();
        let mut reader = BufReader::new(&mut socket).take(4096);
        while reader.read_until(b'\n', &mut head)? != 0 && !head.ends_with(b"\r\n\r\n") {}
        if !head.ends_with(b"\r\n\r\n") || !head.starts_with(b"GET /api/model HTTP/1.1\r\n") {
            return Err(io::Error::other(
                "fixture did not receive the model request",
            ));
        }
        socket.write_all(
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 100\r\nConnection: close\r\n\r\nx",
        )?;
        socket.shutdown(Shutdown::Write)
    });
    let err = client
        .call(&request)
        .err()
        .ok_or("body must be truncated")?;
    assert!(err.is_after_send());
    assert_eq!(
        err.source()
            .and_then(|cause| cause.downcast_ref::<ResponseFramingError>()),
        Some(&ResponseFramingError::TruncatedBody)
    );
    server.join().map_err(|_| "fixture worker panicked")??;
    Ok(())
}

#[test]
fn a_full_hub_is_an_outage_to_retry_never_an_older_service() -> TestResult {
    let (host, _hub, _) = host_with(1)?;
    let mut holder = connection(&host, "zephyr")?;
    holder.resubscribe();
    until(&mut holder, "evt_local_hello")?;
    let mut waiting = connection(&host, "zephyr")?;
    waiting.resubscribe();
    let refusal = waiting.poll_frame();
    assert_eq!(refusal, Err(TransportError::Status { status: 503 }));
    assert!(refusal.is_err_and(|refusal| refusal.is_transient()));
    drop(holder);
    waiting.resubscribe();
    assert!(waiting.subscribed(), "the freed slot was refused");
    until(&mut waiting, "evt_local_hello")?;
    Ok(())
}

#[test]
fn a_waiting_reader_is_woken_by_frames_and_by_its_cancellation() -> TestResult {
    let (host, hub, _) = host_with(1)?;
    let mut idle = connection(&host, "zephyr")?;
    assert_eq!(idle.wait_frame()?, FramePoll::Closed);
    assert!(idle.stream_cancellation().is_none());

    let mut live = connection(&host, "zephyr")?;
    live.resubscribe();
    let cancel = live
        .stream_cancellation()
        .ok_or("an open stream has a guard")?;
    let peer = live.peer();
    let (frames, delivered) = std::sync::mpsc::sync_channel(16);
    let reader = std::thread::spawn(move || loop {
        let frame = live.wait_frame();
        let end = !matches!(frame, Ok(FramePoll::Positioned { .. }));
        if frames.send(frame).is_err() || end {
            return;
        }
    });
    let waited = |marker: &str| -> TestResult {
        loop {
            match delivered.recv_timeout(Duration::from_secs(5))?? {
                FramePoll::Positioned { data, .. } if data.contains(marker) => return Ok(()),
                FramePoll::Positioned { .. } => {}
                other => return Err(format!("{other:?} before {marker}").into()),
            }
        }
    };
    waited("evt_local_hello")?;
    hub.publish(&event("evt_local_waited")?)?;
    waited("evt_local_waited")?;

    // The reader is blocked on a quiet stream; dropping the guard ends it.
    drop(cancel);
    assert_eq!(
        delivered.recv_timeout(Duration::from_secs(5))??,
        FramePoll::Closed
    );
    reader.join().map_err(|_| "the reader panicked")?;

    // The peer reaches the same host, whose only slot the cancelled stream
    // let go of.
    let mut peer = peer;
    let read = WireRequest::new(
        Operation::Catalog(CatalogOperation::ProjectCurrent),
        None,
        None,
    )?;
    assert_eq!(peer.call(&read)?.status, 200);
    peer.resubscribe();
    assert!(peer.subscribed(), "the cancelled stream kept the only slot");
    Ok(())
}
