//! The protocol loop over a real hyper service on loopback and the real
//! bridge with its reader thread, while event subscriptions fail and return.
use crate::backend::tests::boundary_fixture::{wire_request, Result};
use crate::backend::{driver::serve, Backend, Command, Handoff, Selection, Update};
use crate::bridge::Bridge;
use crate::test_support::hyper_peer::{Feed, HyperPeer, Reply, Seen};
use crate::test_support::Profile;
use grapt_api::{ProductHealth, PRODUCT_HEALTH_PATH};
use grapt_client::{
    wire::SessionWireId, Accepted, BasicCredential, Bounds, Client, ContractDouble, Fault,
    FramePoll, HttpConnection, Transport,
};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

const SECRET: &str = "not-a-real-secret";

/// What the service serves. Reads answer from `double`.
struct Service {
    double: ContractDouble,
    /// Replaces `double` when the next subscription opens: what the service
    /// committed while no stream was open to carry it.
    committed: Option<ContractDouble>,
    /// Subscriptions still to refuse.
    refuse: usize,
    /// The subscription with this ordinal opens only after this long.
    hold: Option<(usize, Duration)>,
    /// Subscriptions from this ordinal on open at once and send their
    /// connect only after this long.
    slow_connect: Option<(usize, Duration)>,
    subscriptions: usize,
    feeds: Vec<Feed>,
    /// Snapshot reads are held, unanswered, while this is set.
    hold_snapshots: bool,
    parked: Vec<tokio::sync::oneshot::Sender<Reply>>,
    /// Snapshot reads and stream connects, in the order they happened.
    log: Vec<&'static str>,
}

impl Service {
    fn new(double: ContractDouble) -> Self {
        Self {
            double,
            committed: None,
            refuse: 0,
            hold: None,
            slow_connect: None,
            subscriptions: 0,
            feeds: Vec::new(),
            hold_snapshots: false,
            parked: Vec::new(),
            log: Vec::new(),
        }
    }

    /// A subscription's positioned connect, with nothing committed while no
    /// stream was open.
    fn connect(&mut self) -> Option<String> {
        if let Some(committed) = self.committed.take() {
            self.double = committed;
        }
        self.double.resubscribe();
        let connected = self.double.poll_frame();
        while matches!(self.double.poll_frame(), Ok(frame) if frame != FramePoll::Idle) {}
        let Ok(FramePoll::Positioned { id, data }) = connected else {
            return None;
        };
        self.log.push("connected");
        Some(format!("id: {id}\ndata: {data}\n\n"))
    }

    /// Open a subscription that starts with its connect.
    fn open(&mut self) -> Reply {
        let Some(first) = self.connect() else {
            return Reply::Chunks(500, Vec::new());
        };
        let (feed, reply) = Feed::open_with(first.as_bytes());
        self.feeds.push(feed);
        reply
    }
}

/// Open a subscription now and send its connect after `wait`.
fn open_slowly(service: &Arc<Mutex<Service>>, wait: Duration) -> Reply {
    let (feed, reply) = Feed::open();
    let service = Arc::clone(service);
    std::thread::spawn(move || {
        std::thread::sleep(wait);
        let first = service.lock().ok().and_then(|mut held| held.connect());
        if let Some(first) = first {
            let _ = feed.send(first.as_bytes());
        }
        if let Ok(mut held) = service.lock() {
            held.feeds.push(feed);
        }
    });
    reply
}

fn answer(service: &Arc<Mutex<Service>>, seen: &Seen, health: &str) -> Reply {
    if seen.path == PRODUCT_HEALTH_PATH {
        return Reply::Chunks(200, vec![health.as_bytes().to_vec()]);
    }
    let Ok(mut held) = service.lock() else {
        return Reply::Chunks(500, Vec::new());
    };
    if seen.path == "/api/event" {
        held.subscriptions += 1;
        if held.refuse > 0 {
            held.refuse -= 1;
            return Reply::Chunks(503, Vec::new());
        }
        let ordinal = held.subscriptions;
        if let Some((_, wait)) = held.slow_connect.filter(|(from, _)| ordinal >= *from) {
            return open_slowly(service, wait);
        }
        if let Some((_, wait)) = held.hold.filter(|(at, _)| *at == ordinal) {
            let (send, later) = tokio::sync::oneshot::channel();
            let service = Arc::clone(service);
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                if let Ok(mut held) = service.lock() {
                    let _ = send.send(held.open());
                }
            });
            return Reply::Later(later);
        }
        return held.open();
    }
    if seen.path.ends_with("/snapshot") {
        held.log.push("snapshot");
        if held.hold_snapshots {
            let (send, later) = tokio::sync::oneshot::channel();
            held.parked.push(send);
            return Reply::Later(later);
        }
    }
    let target = match seen.query.as_str() {
        "" => seen.path.clone(),
        query => format!("{}?{query}", seen.path),
    };
    match wire_request(&seen.method, &target, &seen.body)
        .map_err(|error| error.to_string())
        .and_then(|wire| held.double.call(&wire).map_err(|error| error.to_string()))
    {
        Ok(response) => Reply::Chunks(response.status, vec![response.body]),
        Err(error) => Reply::Chunks(500, vec![error.into_bytes()]),
    }
}

/// A double holding two sessions, the second with one turn run. A turn
/// blocked on a permission has not finished, durably either.
fn seeded(blocked: bool) -> Result<(ContractDouble, SessionWireId, SessionWireId)> {
    let mut client = Client::new(ContractDouble::new(), Bounds::PRODUCTION);
    client.refresh_projects()?;
    let project = client.projects().first().ok_or("project")?.clone();
    client.select_project(&project)?;
    let agent = client.agents().first().ok_or("agent")?.id.clone();
    client.select_agent(&agent)?;
    let model = client.models().first().ok_or("model")?.clone();
    client.select_model(&model)?;
    let first = client.create_session()?;
    let second = client.create_session()?;
    let mut double = std::mem::replace(client.peer_mut(), ContractDouble::new());
    if blocked {
        double.set_fault(Fault::BlockedOnPermission);
    }
    double.run_turn(&second, "a turn", "done");
    Ok((double, first, second))
}

struct Wire {
    backend: Backend,
    service: Arc<Mutex<Service>>,
    _peer: HyperPeer,
    _profile: Profile,
}

impl Wire {
    /// Launch the protocol loop on `session` against `service`.
    fn start(service: Service, session: &SessionWireId) -> Result<Self> {
        let health = ProductHealth::new(12345, "r-restart", "fixture", SECRET)?.encoded()?;
        let service = Arc::new(Mutex::new(service));
        let served = Arc::clone(&service);
        let peer = HyperPeer::start(move |seen| answer(&served, seen, &health))?;
        let profile = Profile::new()?;
        profile.publish_at(peer.address, SECRET, false)?;
        let mut config = profile.config()?;
        config.session = Some(session.clone());
        let (wake, ready) = mpsc::sync_channel(1);
        let (ui_wake, _ui_ready) = mpsc::sync_channel(1);
        let bridge = Bridge::open(config.clone(), crate::backend::driver::BOUNDS, wake.clone())?;
        let client = Client::new(bridge, crate::backend::driver::BOUNDS);
        let (commands, received) = mpsc::channel();
        let updates = Handoff::default();
        let worker_updates = updates.clone();
        let worker_wake = wake.clone();
        std::thread::spawn(move || {
            let result = serve(
                config,
                received,
                &worker_updates,
                ready,
                worker_wake,
                &ui_wake,
                client,
            );
            if let Err(message) = result {
                worker_updates.fail(crate::backend::Failure {
                    message,
                    unattached: false,
                });
            }
        });
        Ok(Self {
            backend: Backend {
                commands,
                updates,
                wake,
            },
            service,
            _peer: peer,
            _profile: profile,
        })
    }

    fn command(&self, command: Command) -> Result {
        let envelope = self.backend.updates.envelope(command);
        self.backend.updates.handed();
        self.backend.commands.send(envelope)?;
        let _ = self.backend.wake.try_send(());
        Ok(())
    }

    /// The first view `accept` takes within ten seconds, or the last seen.
    fn until(&self, mut accept: impl FnMut(&Update) -> bool) -> Result<Update> {
        let began = tokio::time::Instant::now();
        let mut last = None;
        while began.elapsed() < Duration::from_secs(10) {
            match self.backend.take_update() {
                Some(update) => {
                    let update = update.map_err(|failure| failure.message)?;
                    if accept(&update) {
                        return Ok(update);
                    }
                    last = Some((
                        update.startup,
                        update.status,
                        update.activity.observed_running,
                    ));
                }
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        Err(
            format!("the view never settled; last (startup, status, observed running): {last:?}")
                .into(),
        )
    }

    fn subscriptions(&self) -> Result<usize> {
        self.with(|service| service.subscriptions)
    }

    fn with<T>(&self, change: impl FnOnce(&mut Service) -> T) -> Result<T> {
        Ok(change(
            &mut *self.service.lock().map_err(|_| "service lock")?,
        ))
    }

    /// Wait up to ten seconds for the service to reach `state`.
    fn serving(&self, mut state: impl FnMut(&Service) -> bool) -> Result {
        let began = tokio::time::Instant::now();
        while began.elapsed() < Duration::from_secs(10) {
            if self.with(|service| state(service))? {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let log = self.with(|service| service.log.clone())?;
        Err(format!("the service never got there: {log:?}").into())
    }
}

#[test]
fn a_launch_whose_first_subscriptions_are_refused_attaches_once_one_opens() -> Result {
    let (double, first, _) = seeded(false)?;
    let mut service = Service::new(double);
    service.refuse = 2;
    let wire = Wire::start(service, &first)?;
    let update = wire.until(|update| update.prompt_ready && update.connection.connected)?;
    assert_eq!(update.selected.as_ref(), Some(&first));
    assert_eq!(wire.subscriptions()?, 3);
    Ok(())
}

#[test]
fn a_turn_that_ended_while_no_stream_was_open_settles_once_one_returns() -> Result {
    let (running, first, second) = seeded(true)?;
    let (finished, ..) = seeded(false)?;
    let mut service = Service::new(running);
    // The selection's subscription opens late, and only after the turn's
    // end was committed with no stream to carry it.
    service.committed = Some(finished);
    service.hold = Some((2, Duration::from_secs(1)));
    let wire = Wire::start(service, &first)?;
    wire.until(|update| update.prompt_ready && update.connection.connected)?;
    wire.command(Command::Select(Selection { id: second.clone() }))?;
    wire.until(|update| {
        update.selected.as_ref() == Some(&second)
            && update.connection.connected
            && update.activity.observed_running == Some(false)
    })?;
    // Settled, not passing through: no later view shows the turn running.
    let began = tokio::time::Instant::now();
    while began.elapsed() < Duration::from_millis(500) {
        if let Some(update) = wire.backend.take_update() {
            let update = update.map_err(|failure| failure.message)?;
            assert_ne!(
                update.activity.observed_running,
                Some(true),
                "the ended turn showed running again"
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(wire.subscriptions()?, 2);
    Ok(())
}

#[test]
fn a_reload_cut_off_with_its_stream_waits_for_the_replacement_to_prove_itself() -> Result {
    let (double, _, second) = seeded(false)?;
    let mut service = Service::new(double);
    // The replacement opens at once but proves itself late, so a reload
    // sent before its connect shows.
    service.slow_connect = Some((2, Duration::from_secs(1)));
    let wire = Wire::start(service, &second)?;
    wire.until(|update| update.prompt_ready && update.connection.connected)?;
    wire.with(|service| service.hold_snapshots = true)?;
    wire.command(Command::Submit("/rewind".into()))?;
    wire.serving(|service| !service.parked.is_empty())?;
    // The stream ends while the rewind's reload is unanswered.
    wire.with(|service| {
        service.hold_snapshots = false;
        service.parked.clear();
        service.feeds.clear();
        service.log.push("closed");
    })?;
    // Settled once a reload followed the cut.
    wire.serving(|service| {
        service.log.ends_with(&["snapshot"])
            && service.log.iter().rev().any(|entry| *entry == "closed")
    })?;
    let log = wire.with(|service| service.log.clone())?;
    let after = log
        .iter()
        .rposition(|entry| *entry == "closed")
        .map_or(&log[..], |at| &log[at..]);
    assert_eq!(
        after.get(1),
        Some(&"connected"),
        "a reload went ahead of the replacement's connect: {log:?}"
    );
    Ok(())
}

#[test]
fn a_rewind_reload_waits_for_its_fresh_stream_to_prove_itself() -> Result {
    let (double, _, second) = seeded(false)?;
    let mut service = Service::new(double);
    // The rewind's fresh stream opens at once but proves itself late.
    service.slow_connect = Some((2, Duration::from_secs(1)));
    let service = Arc::new(Mutex::new(service));
    let health = ProductHealth::new(12345, "r-restart", "fixture", SECRET)?.encoded()?;
    let served = Arc::clone(&service);
    let peer = HyperPeer::start(move |seen| answer(&served, seen, &health))?;
    let connection = HttpConnection::attach(
        peer.address,
        BasicCredential::new("fixture", SECRET)?,
        Bounds::PRODUCTION,
    );
    let mut client = Client::new(connection, Bounds::PRODUCTION);
    let logged = |entry: &'static str| -> Result<bool> {
        Ok(service
            .lock()
            .map_err(|_| "service lock")?
            .log
            .contains(&entry))
    };
    client.select(&second)?;
    let began = tokio::time::Instant::now();
    while !logged("snapshot")? && began.elapsed() < Duration::from_secs(10) {
        client.pump()?;
        std::thread::sleep(Duration::from_millis(2));
    }
    client.pump()?;
    let preview = client.prepare_rewind(1)?;
    let answer = client.peer_mut().call(&preview.request);
    let Accepted::Next(cut) = client.accept(preview, answer)? else {
        return Err("the preview leads to the cut".into());
    };
    let answer = client.peer_mut().call(&cut.request);
    client.accept(cut, answer)?;
    service
        .lock()
        .map_err(|_| "service lock")?
        .log
        .push("rewound");
    let began = tokio::time::Instant::now();
    let reloaded = |log: &[&str]| {
        log.iter()
            .rev()
            .take_while(|e| **e != "rewound")
            .any(|e| *e == "snapshot")
    };
    loop {
        let log = service.lock().map_err(|_| "service lock")?.log.clone();
        if reloaded(&log) {
            let after = log
                .iter()
                .rposition(|e| *e == "rewound")
                .map_or(&log[..], |at| &log[at..]);
            assert_eq!(
                after,
                ["rewound", "connected", "snapshot"],
                "the rewind's reload must follow its stream's connect: {log:?}"
            );
            return Ok(());
        }
        if began.elapsed() > Duration::from_secs(10) {
            return Err(format!("the rewind never reloaded: {log:?}").into());
        }
        client.pump()?;
        std::thread::sleep(Duration::from_millis(2));
    }
}
