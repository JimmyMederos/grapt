//! The protocol loop over a real hyper service on loopback and the real
//! bridge with its reader thread, while event subscriptions fail and return.
use crate::backend::tests::boundary_fixture::{wire_request, Result};
use crate::backend::{driver::serve, Backend, Command, Handoff, Selection, Update};
use crate::bridge::Bridge;
use crate::test_support::hyper_peer::{Feed, HyperPeer, Reply, Seen};
use crate::test_support::Profile;
use grapt_api::{ProductHealth, PRODUCT_HEALTH_PATH};
use grapt_client::{
    wire::{SessionWireId, Spelled},
    Accepted, BasicCredential, Bounds, Client, ContractDouble, FramePoll, HttpConnection,
    Transport,
};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

const SECRET: &str = "not-a-real-secret";

/// What the service serves. Reads answer from `double`.
struct Service {
    double: ContractDouble,
    /// Subscriptions still to refuse.
    refuse: usize,
    /// Subscriptions from this ordinal on open at once and send their
    /// connect only after this long.
    slow_connect: Option<(usize, Duration)>,
    subscriptions: usize,
    feeds: Vec<Feed>,
    /// Snapshot reads are held, unanswered, while this is set.
    hold_snapshots: bool,
    /// Message reads naming this Session are held, unanswered.
    hold_previews: Option<String>,
    parked: Vec<tokio::sync::oneshot::Sender<Reply>>,
    /// While set, prompts are answered only once released.
    held_prompts: Option<Vec<(tokio::sync::oneshot::Sender<Reply>, Reply)>>,
    /// Every other request as `METHOD path`, in order.
    requests: Vec<String>,
    /// Snapshot reads and stream connects, in the order they happened.
    log: Vec<&'static str>,
    /// A `POST` whose path ends so closes every stream, as a conversation
    /// cut's invalidation does, and is answered shortly after with this
    /// status: 200 serves the double's answer; 0 drops the reply.
    close_on: Option<(&'static str, u16)>,
}

impl Service {
    fn new(double: ContractDouble) -> Self {
        Self {
            double,
            refuse: 0,
            slow_connect: None,
            subscriptions: 0,
            feeds: Vec::new(),
            hold_snapshots: false,
            hold_previews: None,
            parked: Vec::new(),
            held_prompts: None,
            requests: Vec::new(),
            log: Vec::new(),
            close_on: None,
        }
    }

    /// A subscription's positioned connect, with nothing queued before it.
    fn connect(&mut self) -> Option<String> {
        self.double.resubscribe();
        let connected = self.double.poll_frame();
        while matches!(self.double.poll_frame(), Ok(frame) if frame != FramePoll::Idle) {}
        let Ok(FramePoll::Positioned { id, data }) = connected else {
            return None;
        };
        self.log.push("connected");
        Some(format!("id: {id}\ndata: {data}\n\n"))
    }

    /// Every prompt posted, as `POST path`, in order.
    fn prompts(&self) -> Vec<String> {
        let prompts = self
            .requests
            .iter()
            .filter(|seen| seen.ends_with("/prompt"));
        prompts.cloned().collect()
    }

    /// Close every stream, then send `reply` once the client has had time
    /// to see the stream end.
    fn close_then(&mut self, reply: Reply) -> Reply {
        self.feeds.clear();
        self.log.push("closed");
        let (send, later) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let _ = send.send(reply);
        });
        Reply::Later(later)
    }

    /// Open a subscription that starts with its connect.
    fn open(&mut self) -> Reply {
        let Some(first) = self.connect() else {
            return Reply::Body(500, Vec::new());
        };
        let (feed, reply) = Feed::open(first.as_bytes());
        self.feeds.push(feed);
        reply
    }
}

/// Open a subscription now and send its connect after `wait`.
fn open_slowly(service: &Arc<Mutex<Service>>, wait: Duration) -> Reply {
    let (feed, reply) = Feed::open(&[]);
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
        return Reply::Body(200, health.as_bytes().to_vec());
    }
    let Ok(mut held) = service.lock() else {
        return Reply::Body(500, Vec::new());
    };
    if seen.path == "/api/event" {
        held.subscriptions += 1;
        if held.refuse > 0 {
            held.refuse -= 1;
            return Reply::Body(503, Vec::new());
        }
        let ordinal = held.subscriptions;
        if let Some((_, wait)) = held.slow_connect.filter(|(from, _)| ordinal >= *from) {
            return open_slowly(service, wait);
        }
        return held.open();
    }
    let preview = held
        .hold_previews
        .as_deref()
        .is_some_and(|session| seen.path.contains(session) && seen.path.ends_with("/message"));
    if preview {
        held.log.push("preview");
    }
    held.requests.push(format!("{} {}", seen.method, seen.path));
    if seen.path.ends_with("/snapshot") {
        held.log.push("snapshot");
    }
    if preview || (seen.path.ends_with("/snapshot") && held.hold_snapshots) {
        let (send, later) = tokio::sync::oneshot::channel();
        held.parked.push(send);
        return Reply::Later(later);
    }
    let closing = held
        .close_on
        .filter(|(suffix, _)| seen.method == "POST" && seen.path.ends_with(suffix));
    if let Some((_, status)) = closing.filter(|(_, status)| *status != 200) {
        let reply = if status == 0 {
            Reply::Drop
        } else {
            let refused =
                br#"{"_tag":"ConflictError","message":"fixture refusal","resource":"execution"}"#;
            Reply::Body(status, refused.to_vec())
        };
        return held.close_then(reply);
    }
    let target = match seen.query.as_str() {
        "" => seen.path.clone(),
        query => format!("{}?{query}", seen.path),
    };
    let reply = match wire_request(&seen.method, &target, &seen.body)
        .map_err(|error| error.to_string())
        .and_then(|wire| held.double.call(&wire).map_err(|error| error.to_string()))
    {
        Ok(response) => Reply::Body(response.status, response.body),
        Err(error) => Reply::Body(500, error.into_bytes()),
    };
    if closing.is_some() {
        return held.close_then(reply);
    }
    if let Some(held) = held
        .held_prompts
        .as_mut()
        .filter(|_| seen.path.ends_with("/prompt"))
    {
        let (send, later) = tokio::sync::oneshot::channel();
        held.push((send, reply));
        return Reply::Later(later);
    }
    reply
}

fn with<T>(service: &Mutex<Service>, change: impl FnOnce(&mut Service) -> T) -> Result<T> {
    Ok(change(&mut *service.lock().map_err(|_| "service lock")?))
}

/// Serve `service` from a hyper peer on loopback.
fn host(service: Service) -> Result<(Arc<Mutex<Service>>, HyperPeer)> {
    let health = ProductHealth::new(12345, "r-restart", "fixture", SECRET)?.encoded()?;
    let service = Arc::new(Mutex::new(service));
    let served = Arc::clone(&service);
    let peer = HyperPeer::start(move |seen| answer(&served, seen, &health))?;
    Ok((service, peer))
}

/// A double holding two sessions, the second with one turn run.
fn seeded() -> Result<(ContractDouble, SessionWireId, SessionWireId)> {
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
        let (service, peer) = host(service)?;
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
            if let Err(error) = result {
                worker_updates.fail(crate::backend::Failure::Ended(error));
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

    fn command(&self, command: Command) -> Result<crate::backend::CommandId> {
        let envelope = self.backend.updates.envelope(command);
        let id = envelope.0;
        self.backend.updates.handed();
        self.backend.commands.send(envelope)?;
        let _ = self.backend.wake.try_send(());
        Ok(id)
    }

    /// The first view `accept` takes within ten seconds.
    fn until(&self, mut accept: impl FnMut(&Update) -> bool) -> Result<Update> {
        let began = tokio::time::Instant::now();
        while began.elapsed() < Duration::from_secs(10) {
            match self.backend.take_update() {
                Some(update) => match update? {
                    update if accept(&update) => return Ok(update),
                    _ => {}
                },
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        Err("the view never settled".into())
    }

    fn with<T>(&self, change: impl FnOnce(&mut Service) -> T) -> Result<T> {
        with(&self.service, change)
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
    let (double, first, _) = seeded()?;
    let mut service = Service::new(double);
    service.refuse = 2;
    let wire = Wire::start(service, &first)?;
    let update = wire.until(|update| update.prompt_ready && update.connection.connected)?;
    assert_eq!(update.selected.as_ref(), Some(&first));
    assert_eq!(wire.with(|service| service.subscriptions)?, 3);
    Ok(())
}

#[test]
fn a_reload_cut_off_with_its_stream_waits_for_the_replacement_to_prove_itself() -> Result {
    let (double, _, second) = seeded()?;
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
    let (double, _, second) = seeded()?;
    let mut service = Service::new(double);
    // The rewind's fresh stream opens at once but proves itself late.
    service.slow_connect = Some((2, Duration::from_secs(1)));
    let (service, peer) = host(service)?;
    let connection = HttpConnection::attach(
        peer.address,
        BasicCredential::new("fixture", SECRET)?,
        Bounds::PRODUCTION,
    );
    let mut client = Client::new(connection, Bounds::PRODUCTION);
    client.select(&second)?;
    let began = tokio::time::Instant::now();
    while !with(&service, |held| held.log.contains(&"snapshot"))?
        && began.elapsed() < Duration::from_secs(10)
    {
        client.pump()?;
        std::thread::sleep(Duration::from_millis(2));
    }
    client.pump()?;
    let preview = client.prepare_rewind(1, None)?;
    let answer = client.peer_mut().call(&preview.request);
    let Accepted::Next(cut) = client.accept(preview, answer)? else {
        return Err("the preview leads to the cut".into());
    };
    let answer = client.peer_mut().call(&cut.request);
    client.accept(cut, answer)?;
    with(&service, |held| held.log.push("rewound"))?;
    let began = tokio::time::Instant::now();
    loop {
        let log = with(&service, |held| held.log.clone())?;
        let after = log
            .iter()
            .rposition(|e| *e == "rewound")
            .map_or(&log[..], |at| &log[at..]);
        // Settled once a reload followed the rewind.
        if after.contains(&"snapshot") {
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

#[test]
fn a_family_preview_left_unanswered_never_holds_the_loop_off_its_stream() -> Result {
    let (mut double, first, _) = seeded()?;
    let child = double
        .create_child_session("child", &first)
        .ok_or("child")?;
    let mut service = Service::new(double);
    service.hold_previews = Some(grapt_client::wire::Spelled::spelled(&child).to_owned());
    let wire = Wire::start(service, &first)?;
    wire.until(|update| update.prompt_ready && update.connection.connected)?;
    wire.serving(|service| service.log.contains(&"preview"))?;
    // A foreground search is answered while the preview still waits.
    let search = wire.command(Command::SessionSearch("child".into()))?;
    wire.until(|update| update.outcomes.iter().any(|settled| settled.id == search))?;
    wire.with(|service| {
        service.feeds.clear();
        service.log.push("closed");
    })?;
    // The cut stream is replaced and proven while the preview still waits.
    wire.serving(|service| {
        let mut after = service.log.iter().skip_while(|entry| **entry != "closed");
        after.any(|entry| *entry == "connected")
    })?;
    assert_eq!(wire.with(|service| service.parked.len())?, 1);
    wire.until(|update| update.connection.connected && update.prompt_ready)?;
    Ok(())
}

/// Apply one view to the UI in the order the terminal loop does: a current
/// view installs its selection before the results it carries are delivered.
fn install(ui: &mut crate::ui::Ui, update: Update) {
    let current = ui.accept_selection_update(update.selection, &mut []);
    if current {
        ui.input.sending.observe(update.selected.clone());
    }
    crate::deliver(ui, update.outcomes, current);
}

/// Install views until the UI shows `id`.
fn shown(wire: &Wire, ui: &mut crate::ui::Ui, id: &SessionWireId) -> Result {
    let began = tokio::time::Instant::now();
    while ui.views.pending.is_some() || ui.input.sending.selected.as_ref() != Some(id) {
        if began.elapsed() > Duration::from_secs(10) {
            return Err("the switch never showed".into());
        }
        match wire.backend.take_update() {
            Some(update) => install(ui, update?),
            None => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    Ok(())
}

/// Send what the queue releases, as the terminal loop does.
fn advance(wire: &Wire, ui: &mut crate::ui::Ui) -> Result {
    if let Some(text) = ui.input.sending.next() {
        wire.command(Command::Submit(text.clone()))?;
        ui.input.sending.start(text);
    }
    Ok(())
}

#[test]
fn text_queued_while_the_selection_is_unknown_follows_the_session_that_accepted() -> Result {
    let (double, first, other) = seeded()?;
    let wire = Wire::start(Service::new(double), &first)?;
    let mut ui = crate::ui::Ui::new(false);
    install(&mut ui, wire.until(|update| update.prompt_ready)?);
    // A resync leaves the selection unknown: text sent now names no Session.
    ui.input.sending.observe(None);
    wire.with(|service| service.held_prompts = Some(Vec::new()))?;
    wire.command(Command::Submit("first task".into()))?;
    ui.input.sending.start("first task".into());
    ui.input.sending.queue("typed meanwhile".into())?;
    wire.serving(|service| service.prompts().len() == 1)?;
    // The operator switches away before the acceptance is heard, and the
    // occupied hand-off makes the acceptance land in the switch's view.
    let select = |id: &SessionWireId| wire.command(Command::Select(Selection { id: id.clone() }));
    ui.views.pending = Some(select(&other)?);
    wire.serving(|_| !wire.backend.updates.vacant())?;
    let held = wire.with(|service| service.held_prompts.take())?;
    for (send, reply) in held.unwrap_or_default() {
        let _ = send.send(reply);
    }
    let snapshot = format!("GET /api/session/{}/snapshot", other.spelled());
    wire.serving(|service| service.requests.contains(&snapshot))?;
    std::thread::sleep(Duration::from_millis(300));
    shown(&wire, &mut ui, &other)?;
    advance(&wire, &mut ui)?;
    // Shown again, the Session that accepted the first prompt receives it.
    ui.views.pending = Some(select(&first)?);
    shown(&wire, &mut ui, &first)?;
    ui.input.sending.resume();
    advance(&wire, &mut ui)?;
    wire.serving(|service| service.prompts().len() == 2)?;
    let accepted = format!("POST /api/session/{}/prompt", first.spelled());
    let prompts = wire.with(|service| service.prompts())?;
    assert_eq!(prompts, [accepted.clone(), accepted], "sent where shown");
    Ok(())
}

/// The connects and snapshot reads logged after the last `mark`.
fn since(service: &Mutex<Service>, mark: &str) -> Result<Vec<&'static str>> {
    let log = with(service, |service| service.log.clone())?;
    let at = log
        .iter()
        .rposition(|entry| *entry == mark)
        .ok_or("unmarked")?;
    Ok(log[at + 1..].to_vec())
}

/// The stream naming the Session switched to proves itself late.
fn proving_late(double: ContractDouble) -> Service {
    let mut service = Service::new(double);
    service.slow_connect = Some((2, Duration::from_millis(500)));
    service
}

#[test]
fn a_switch_reads_the_new_session_only_after_its_stream_proves_itself() -> Result {
    let (double, first, second) = seeded()?;
    let wire = Wire::start(proving_late(double), &first)?;
    wire.until(|update| update.prompt_ready && update.connection.connected)?;
    wire.with(|service| service.log.push("switched"))?;
    wire.command(Command::Select(Selection { id: second }))?;
    wire.serving(|service| service.log.ends_with(&["snapshot"]) && service.subscriptions > 1)?;
    assert_eq!(since(&wire.service, "switched")?, ["connected", "snapshot"]);
    Ok(())
}

/// The same switch over a plain HTTP connection, whose stream is replaced
/// only once the client next subscribes.
#[test]
fn an_http_switch_reads_the_new_session_only_after_its_stream_proves_itself() -> Result {
    let (double, first, second) = seeded()?;
    let (service, peer) = host(proving_late(double))?;
    let credential = BasicCredential::new("fixture", SECRET)?;
    let connection = HttpConnection::attach(peer.address, credential, Bounds::PRODUCTION);
    let mut client = Client::new(connection, Bounds::PRODUCTION);
    let pump_until = |client: &mut Client<HttpConnection>, mark: &str| -> Result {
        let began = tokio::time::Instant::now();
        while since(&service, mark)?.last() != Some(&"snapshot") {
            if began.elapsed() > Duration::from_secs(10) {
                return Err(format!("never read after {mark}").into());
            }
            client.pump()?;
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    };
    with(&service, |held| held.log.push("started"))?;
    client.select(&first)?;
    pump_until(&mut client, "started")?;
    with(&service, |held| held.log.push("switched"))?;
    client.select(&second)?;
    pump_until(&mut client, "switched")?;
    assert_eq!(since(&service, "switched")?, ["connected", "snapshot"]);
    Ok(())
}

#[path = "stream_recovery/revoked_answers.rs"]
mod revoked_answers;
