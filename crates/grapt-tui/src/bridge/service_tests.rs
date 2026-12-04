//! An injected service carries the whole attachment, and no socket is opened.
use super::*;
use crate::service::{Attached, Cancel, Commands, Events, Limits, Service};
use grapt_api::ProductHealth;
use grapt_client::{wire::session_id, Operation};
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;
use std::time::Duration;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// A host with ONE subscription slot, as a one-subscriber hub has: an
/// attachment is refused while another attachment's stream is still held.
#[derive(Debug)]
struct Injected {
    health: ProductHealth,
    /// The newest stream's feed; the test plays the host through it.
    feed: Mutex<Option<SyncSender<FramePoll>>>,
    attachments: AtomicUsize,
    held: Arc<AtomicUsize>,
    calls: Arc<AtomicU64>,
    watched: Arc<Mutex<Option<WatchedSessions>>>,
}

impl Injected {
    fn new(instance: &str) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            health: ProductHealth::new(1, "test-build", "test", instance)?,
            feed: Mutex::new(None),
            attachments: AtomicUsize::new(0),
            held: Arc::new(AtomicUsize::new(0)),
            calls: Arc::new(AtomicU64::new(0)),
            watched: Arc::new(Mutex::new(None)),
        }))
    }

    fn send(&self, frame: FramePoll) -> Result {
        let feed = self.feed.lock().map_err(|e| e.to_string())?.clone();
        feed.ok_or("no stream is attached")?.send(frame)?;
        Ok(())
    }
}

impl Service for Injected {
    fn attach(&self, _limits: Limits) -> std::result::Result<Attached, String> {
        if self.held.fetch_add(1, Ordering::AcqRel) != 0 {
            self.held.fetch_sub(1, Ordering::AcqRel);
            return Err("the subscription slot is taken".into());
        }
        self.attachments.fetch_add(1, Ordering::AcqRel);
        let (feed, frames) = mpsc::sync_channel(8);
        if let Ok(mut newest) = self.feed.lock() {
            *newest = Some(feed.clone());
        }
        Ok(Attached {
            commands: Box::new(Requests(Arc::clone(&self.calls))),
            events: Box::new(Stream {
                frames,
                feed,
                subscribed: false,
                watched: Arc::clone(&self.watched),
                slot: Arc::clone(&self.held),
            }),
            health: self.health.clone(),
        })
    }
}

/// Commands answered in place, each one counted.
#[derive(Debug)]
struct Requests(Arc<AtomicU64>);

impl Transport for Requests {
    fn call(
        &mut self,
        _request: &WireRequest,
    ) -> std::result::Result<WireResponse, TransportError> {
        self.0.fetch_add(1, Ordering::AcqRel);
        Ok(WireResponse {
            status: 200,
            body: b"[]".to_vec(),
        })
    }
}

impl Connection for Requests {
    fn poll_frame(&mut self) -> std::result::Result<FramePoll, TransportError> {
        Ok(FramePoll::Closed)
    }
    fn resubscribe(&mut self) {}
    fn subscribed(&self) -> bool {
        false
    }
}

impl Commands for Requests {
    fn peer(&self) -> std::result::Result<Box<dyn Commands>, TransportError> {
        Ok(Box::new(Requests(Arc::clone(&self.0))))
    }
    fn verify_pinned(&self) -> std::result::Result<(), TransportError> {
        Ok(())
    }
}

/// A stream that holds the host's slot until it is dropped.
#[derive(Debug)]
struct Stream {
    frames: Receiver<FramePoll>,
    feed: SyncSender<FramePoll>,
    subscribed: bool,
    watched: Arc<Mutex<Option<WatchedSessions>>>,
    slot: Arc<AtomicUsize>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.slot.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Events for Stream {
    fn adopt_watched(&mut self, watched: WatchedSessions) {
        if let Ok(mut held) = self.watched.lock() {
            *held = Some(watched);
        }
    }
    fn resume_from(&mut self, _token: Option<grapt_client::client::ResumeToken>) {}
    fn subscribe(&mut self) {
        self.subscribed = true;
    }
    fn subscribed(&self) -> bool {
        self.subscribed
    }
    fn refusal(&mut self) -> Option<TransportError> {
        None
    }
    fn stream_binding(&self) -> Option<grapt_client::client::StreamBinding> {
        None
    }
    fn wait_frame(&mut self) -> std::result::Result<FramePoll, TransportError> {
        Ok(self.frames.recv().unwrap_or(FramePoll::Closed))
    }
    fn cancellation(&self) -> std::result::Result<Option<Cancel>, TransportError> {
        Ok(Some(Box::new(CloseOnDrop(self.feed.clone()))))
    }
}

/// Ends the stream when dropped, as closing a socket ends a blocked read.
#[derive(Debug)]
struct CloseOnDrop(SyncSender<FramePoll>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.try_send(FramePoll::Closed);
    }
}

fn config(service: &Arc<Injected>, expected: Option<ProductHealth>) -> Result<Config> {
    Ok(Config {
        root: "unused-injected-profile".into(),
        directory: None,
        session: Some(session_id("ses_000000000001")?),
        expected,
        reasoning_effort: None,
        light: false,
        notifications: false,
        prompt: None,
        preset: None,
        service: Some(service.clone()),
    })
}

fn until(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..5_000 {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    false
}

#[test]
fn an_injected_service_streams_serves_commands_and_stops_its_reader() -> Result {
    let service = Injected::new("one")?;
    let config = config(&service, None)?;
    let session = config.session.clone().ok_or("session")?;
    let (wake, _ready) = mpsc::sync_channel(1);
    let mut bridge = Bridge::open(config, Bounds::PRODUCTION, wake)?;
    assert!(bridge.subscribed());
    let watched = service.watched.lock().map_err(|e| e.to_string())?.clone();
    assert_eq!(
        watched.as_ref().and_then(|watched| watched.current()),
        Some(session.as_inner())
    );

    service.send(FramePoll::Frame("{}".into()))?;
    let mut delivered = FramePoll::Idle;
    until(|| {
        delivered = bridge.poll_frame().unwrap_or(FramePoll::Closed);
        delivered != FramePoll::Idle
    });
    assert_eq!(delivered, FramePoll::Frame("{}".into()));

    let request = WireRequest::new(Operation::SessionList, None, None)?;
    assert_eq!(bridge.call(&request)?.status, 200);
    assert_eq!(bridge.read_peer()?.call(&request)?.status, 200);
    assert_eq!(service.calls.load(Ordering::Acquire), 2);

    // Dropping the bridge cancels the stream; the reader ends and drops it.
    drop(bridge);
    assert!(
        until(|| service.held.load(Ordering::Acquire) == 0),
        "the reader kept the injected stream open"
    );
    Ok(())
}

#[test]
fn a_launch_pinned_to_another_product_is_refused_by_an_injected_service() -> Result {
    let service = Injected::new("running")?;
    let other = ProductHealth::new(1, "test-build", "test", "launched")?;
    let (wake, _ready) = mpsc::sync_channel(1);
    let refused = Bridge::open(config(&service, Some(other))?, Bounds::PRODUCTION, wake);
    assert!(refused.is_err_and(|reason| reason.contains("launcher-selected product")));
    assert_eq!(service.held.load(Ordering::Acquire), 0);

    let (wake, _ready) = mpsc::sync_channel(1);
    let pinned = Some(service.health.clone());
    assert!(Bridge::open(config(&service, pinned)?, Bounds::PRODUCTION, wake)?.subscribed());
    Ok(())
}

#[test]
fn a_replacement_reuses_the_only_subscription_slot() -> Result {
    let service = Injected::new("one")?;
    let (wake, _ready) = mpsc::sync_channel(1);
    let mut bridge = Bridge::open(config(&service, None)?, Bounds::PRODUCTION, wake)?;
    service.send(FramePoll::Closed)?;
    assert!(until(|| bridge
        .poll_frame()
        .is_ok_and(|f| f == FramePoll::Closed)));

    let mut installed = bridge.begin_reconnect();
    until(|| {
        installed = bridge.poll_reconnect();
        !matches!(installed, Ok(None))
    });
    // The ended stream let go of the slot before the replacement asked.
    assert_eq!(installed?, Some(true));
    assert_eq!(service.attachments.load(Ordering::Acquire), 2);
    assert_eq!(service.held.load(Ordering::Acquire), 1);
    Ok(())
}

/// A real service in this process, reached through [`LocalHost`]: the
/// credential ingress, the product health route, a Session list and the event
/// route, whose hub admits ONE stream.
mod local {
    use super::*;
    use crate::service::LocalService;
    use grapt_api::auth::{AuthenticationPolicyVersion, SubjectId};
    use grapt_api::auth_basic::BasicAuthVerifier;
    use grapt_api::directory::{MaxPrincipalMappings, SeatDirectoryEntry, SeatPrincipalDirectory};
    use grapt_api::router::{ApiRouterBuilder, MaxRouterModules, RouteMethod, RoutePath};
    use grapt_api::u3a::ServerConnectedEvent;
    use grapt_api::{
        register_dogfood_event_route, register_product_health, AuthenticatedApiService,
        DogfoodEvent, DogfoodEventHub, LocalHost, MaxRequestBodyBytes, SeatTrustBoundary,
        SseLimitValues, SseLimits, WireId,
    };
    use grapt_client::BasicCredential;
    use grapt_types::{ClockAuthority, DeterministicAuthorities, IdAuthority, IdToken, Timestamp};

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
            IdToken::new("local-service-fixed-id").unwrap_or_else(|| panic!("fixture id"))
        }
    }

    struct Hosted {
        host: LocalHost,
        service: Arc<LocalService>,
        hub: Arc<DogfoodEventHub>,
        health: ProductHealth,
    }

    fn hosted() -> Result<Hosted> {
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
        let limits = SseLimits::try_new(SseLimitValues {
            subscribers: 1,
            pending_events: production.pending_events(),
            event_bytes: production.event_bytes(),
            frame_bytes: production.frame_bytes(),
        })?;
        let hello = WireId::parse("evt_tui_hello".to_owned()).ok_or("hello id")?;
        let hub = Arc::new(DogfoodEventHub::try_new(
            limits,
            ServerConnectedEvent::new(hello),
        )?);
        let health = ProductHealth::new(1, "test-build", "test", "local")?;
        let mut builder = ApiRouterBuilder::new(MaxRouterModules::try_new(8)?);
        register_product_health(&mut builder, health.clone(), "test")?;
        builder.register(
            RouteMethod::Get,
            RoutePath::try_new("/api/session")?,
            || async { "[]" },
        )?;
        register_dogfood_event_route(&mut builder, Arc::clone(&hub))?;
        let api = AuthenticatedApiService::new(
            builder.seal(),
            Arc::new(boundary),
            MaxRequestBodyBytes::try_new(64)?,
        );
        let credential = BasicCredential::new("alpha", "zephyr")?;
        let host = LocalHost::start(api)?;
        Ok(Hosted {
            service: Arc::new(LocalService::new(host.clone(), credential)),
            host,
            hub,
            health,
        })
    }

    fn local_config(hosted: &Hosted, expected: Option<ProductHealth>) -> Result<Config> {
        Ok(Config {
            root: "unused-local-profile".into(),
            directory: None,
            session: Some(session_id("ses_000000000001")?),
            expected,
            reasoning_effort: None,
            light: false,
            notifications: false,
            prompt: None,
            preset: None,
            service: Some(hosted.service.clone()),
        })
    }

    fn publish(hub: &DogfoodEventHub, id: &str) -> Result<usize> {
        let id = WireId::parse(id.to_owned()).ok_or("event id")?;
        let event = DogfoodEvent::ServerConnected(ServerConnectedEvent::new(id));
        Ok(hub.publish(&event)?.delivered)
    }

    /// Whether a frame carrying `marker` reaches the bridge before the stream
    /// closes, within a bounded number of polls.
    fn delivered(bridge: &mut Bridge, marker: &str) -> bool {
        until(|| match bridge.poll_frame() {
            Ok(FramePoll::Positioned { data, .. } | FramePoll::Frame(data)) => {
                data.contains(marker)
            }
            _ => false,
        })
    }

    #[test]
    fn a_local_service_streams_serves_commands_and_stops_its_reader() -> Result {
        let hosted = hosted()?;
        let config = local_config(&hosted, None)?;
        let session = config.session.clone().ok_or("session")?;
        let (wake, _ready) = mpsc::sync_channel(1);
        let mut bridge = Bridge::open(config, Bounds::PRODUCTION, wake)?;
        assert!(bridge.subscribed());
        assert!(hosted.hub.windows().has_window(session.as_inner()));
        assert!(delivered(&mut bridge, "evt_tui_hello"));
        publish(&hosted.hub, "evt_tui_live")?;
        assert!(delivered(&mut bridge, "evt_tui_live"));

        let request = WireRequest::new(Operation::SessionList, None, None)?;
        assert_eq!(bridge.call(&request)?.status, 200);
        assert_eq!(bridge.read_peer()?.call(&request)?.status, 200);

        // Dropping the bridge cancels the stream the reader blocks on, with
        // nothing published to wake it: the only slot is free again.
        drop(bridge);
        let freed = until(|| {
            hosted
                .service
                .attach(Limits::new(Bounds::PRODUCTION))
                .is_ok_and(|mut probe| {
                    probe.events.subscribe();
                    probe.events.subscribed()
                })
        });
        assert!(freed, "the reader kept the local stream open");
        Ok(())
    }

    #[test]
    fn a_launch_expecting_another_product_is_refused_by_a_local_service() -> Result {
        let hosted = hosted()?;
        let other = ProductHealth::new(1, "test-build", "test", "launched")?;
        let (wake, _ready) = mpsc::sync_channel(1);
        let refused = Bridge::open(
            local_config(&hosted, Some(other))?,
            Bounds::PRODUCTION,
            wake,
        );
        assert!(refused.is_err_and(|reason| reason.contains("launcher-selected product")));

        let (wake, _ready) = mpsc::sync_channel(1);
        let pinned = Some(hosted.health.clone());
        let bridge = Bridge::open(local_config(&hosted, pinned)?, Bounds::PRODUCTION, wake)?;
        assert!(
            bridge.subscribed(),
            "the refused attachment kept the only slot"
        );
        Ok(())
    }

    #[test]
    fn a_replacement_takes_the_only_slot_the_ended_stream_released() -> Result {
        let hosted = hosted()?;
        let (wake, _ready) = mpsc::sync_channel(1);
        let mut bridge = Bridge::open(local_config(&hosted, None)?, Bounds::PRODUCTION, wake)?;
        assert!(delivered(&mut bridge, "evt_tui_hello"));
        hosted.hub.reconcile();
        assert!(until(|| bridge
            .poll_frame()
            .is_ok_and(|frame| frame == FramePoll::Closed)));

        let mut installed = bridge.begin_reconnect();
        until(|| {
            installed = bridge.poll_reconnect();
            !matches!(installed, Ok(None))
        });
        assert_eq!(installed?, Some(true));
        // The backend's catalog refresh releases the new generation's frames.
        bridge.sessions_dirty.store(false, Ordering::Release);
        publish(&hosted.hub, "evt_tui_replaced")?;
        assert!(delivered(&mut bridge, "evt_tui_replaced"));
        Ok(())
    }

    #[test]
    fn local_recovery_refuses_a_host_naming_another_product() -> Result {
        let hosted = hosted()?;
        let credential = BasicCredential::new("alpha", "zephyr")?;
        let mut events =
            grapt_client::LocalConnection::new(hosted.host.clone(), credential, Bounds::PRODUCTION);
        events.pin_product(ProductHealth::new(1, "test-build", "test", "launched")?);
        let other = |refusal: &TransportError| refusal.to_string().contains("different product");

        events.resubscribe();
        assert!(!Connection::subscribed(&events));
        assert!(events.poll_frame().is_err_and(|refusal| other(&refusal)));

        let mut reconnected = events.begin_reconnect();
        until(|| {
            if matches!(reconnected, Ok(None)) {
                reconnected = events.poll_reconnect();
            }
            !matches!(reconnected, Ok(None))
        });
        assert!(reconnected.is_err_and(|refusal| other(&refusal)));
        assert!(!Connection::subscribed(&events));

        events.pin_product(hosted.health.clone());
        events.resubscribe();
        assert!(
            Connection::subscribed(&events),
            "the host naming the pinned product was refused"
        );
        Ok(())
    }
}
