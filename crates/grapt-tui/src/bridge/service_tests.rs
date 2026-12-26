//! A service in this process carries the whole attachment through its
//! local host, and no socket is opened.
use super::*;
use crate::service::{Limits, Service};
use crate::test_support::settled;
use grapt_api::ProductHealth;
use grapt_client::{wire::session_id, Operation, SessionOperation};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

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
    use grapt_api::wire::ServerConnectedEvent;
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
            runtime: None,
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
        settled(|| match bridge.poll_frame() {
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

        let request = WireRequest::new(Operation::Session(SessionOperation::List), None, None)?;
        assert_eq!(bridge.call(&request)?.status, 200);
        assert_eq!(bridge.read_peer()?.call(&request)?.status, 200);

        // Dropping the bridge cancels the stream the reader blocks on, with
        // nothing published to wake it: the only slot is free again.
        drop(bridge);
        let freed = settled(|| {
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
        assert!(
            refused.is_err_and(|reason| reason.to_string().contains("launcher-selected product"))
        );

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
        assert!(settled(|| bridge
            .poll_frame()
            .is_ok_and(|frame| frame == FramePoll::Closed)));

        let mut installed = bridge.begin_reconnect();
        settled(|| {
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
        settled(|| {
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

    /// A service still starting: nothing accepts its connections until it
    /// is marked ready, then it is the hosted service.
    #[derive(Debug)]
    struct Starting {
        ready: AtomicBool,
        hosted: Arc<LocalService>,
    }

    impl Service for Starting {
        fn attach(
            &self,
            limits: Limits,
        ) -> std::result::Result<crate::service::Attached, crate::service::AttachError> {
            if self.ready.load(Ordering::Acquire) {
                self.hosted.attach(limits)
            } else {
                Err(TransportError::Io {
                    reason: "connect: connection refused".into(),
                }
                .into())
            }
        }
    }

    fn starting(
        hosted: &Hosted,
        expected: Option<ProductHealth>,
    ) -> Result<(Arc<Starting>, Bridge)> {
        let starting = Arc::new(Starting {
            ready: AtomicBool::new(false),
            hosted: hosted.service.clone(),
        });
        let config = Config {
            service: Some(starting.clone()),
            ..local_config(hosted, expected)?
        };
        let (wake, _ready) = mpsc::sync_channel(1);
        let bridge = Bridge::open(config, Bounds::PRODUCTION, wake)?;
        assert!(!bridge.subscribed(), "attached to a service not ready");
        Ok((starting, bridge))
    }

    /// One recovery attempt, settled: installed, refused, or still pending.
    fn recover(bridge: &mut Bridge) -> std::result::Result<Option<bool>, TransportError> {
        let mut attempt = bridge.begin_reconnect();
        settled(|| {
            if matches!(attempt, Ok(None)) {
                attempt = bridge.poll_reconnect();
            }
            !matches!(attempt, Ok(None))
        });
        attempt
    }

    #[test]
    fn a_window_opened_before_its_service_is_ready_attaches_once_it_is() -> Result {
        let hosted = hosted()?;
        let pinned = Some(hosted.health.clone());
        let (starting, mut bridge) = starting(&hosted, pinned)?;
        assert!(recover(&mut bridge).is_err(), "a starting service attached");
        assert!(!bridge.subscribed());

        starting.ready.store(true, Ordering::Release);
        assert_eq!(recover(&mut bridge)?, Some(true));
        assert!(bridge.subscribed());
        bridge.sessions_dirty.store(false, Ordering::Release);
        publish(&hosted.hub, "evt_tui_ready")?;
        assert!(delivered(&mut bridge, "evt_tui_ready"));
        Ok(())
    }

    #[test]
    fn a_window_opened_early_keeps_the_launchers_pin_until_it_attaches() -> Result {
        let hosted = hosted()?;
        let other = ProductHealth::new(1, "test-build", "test", "launched")?;
        let (starting, mut bridge) = starting(&hosted, Some(other))?;
        starting.ready.store(true, Ordering::Release);
        assert!(recover(&mut bridge)
            .is_err_and(|refusal| refusal.to_string().contains("launcher-selected product")));
        assert!(!bridge.subscribed());
        Ok(())
    }

    #[test]
    fn a_window_fails_fast_when_first_attach_returns_401_or_another_product() -> Result {
        #[derive(Debug)]
        struct Refusing(&'static str);
        impl Service for Refusing {
            fn attach(
                &self,
                _limits: Limits,
            ) -> std::result::Result<crate::service::Attached, crate::service::AttachError>
            {
                Err(TransportError::Io {
                    reason: self.0.to_owned(),
                }
                .into())
            }
        }

        let hosted = hosted()?;
        for reason in [
            "product authentication/health returned 401; repair the profile or restart the product",
            "endpoint belongs to a different product; restart the terminal",
            "product health DTO is invalid",
        ] {
            let config = Config {
                service: Some(Arc::new(Refusing(reason))),
                ..local_config(&hosted, Some(hosted.health.clone()))?
            };
            let (wake, _ready) = mpsc::sync_channel(1);
            let err = Bridge::open(config, Bounds::PRODUCTION, wake)
                .err()
                .ok_or("credential or product refusal must not enter the recovery loop")?;
            assert!(
                err.to_string().contains(reason),
                "unexpected error for {reason}: {err}"
            );
        }
        Ok(())
    }
}
