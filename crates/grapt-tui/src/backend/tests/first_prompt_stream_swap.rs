//! Real `Backend::start` + `Bridge::open` + cancellable event stream witness
//! for first-prompt submission on a fresh `New session`.
use crate::backend::{send_tracked, Backend, Command, Outcome, SubmissionSettlement};
use crate::service::{AttachError, Attached, Cancel, Commands, Events, Limits, Service};
use crate::test_support::Profile;
use crate::ui::Ui;
use grapt_api::ProductHealth;
use grapt_client::{
    client::{ResumeToken, StreamBinding},
    Connection, ContractDouble, FramePoll, Operation, SessionOperation, Transport, TransportError,
    WatchedSessions, WireRequest, WireResponse,
};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc, Condvar, Mutex,
};
use std::time::Duration;
use tokio::time::Instant;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Cancellable in-process service backed by `ContractDouble`: dropping the
/// stream `Cancel` handle closes the reader's blocked `wait_frame`, exactly as
/// `LocalService` and HTTP SSE sockets do when `Bridge::watch_session` fires.
#[derive(Debug)]
struct SwappingService {
    double: Arc<Mutex<ContractDouble>>,
    connected: FramePoll,
    health: ProductHealth,
    fail_prompt: Arc<AtomicBool>,
    subscriptions: Arc<AtomicUsize>,
    watched: Arc<Mutex<Vec<WatchedSessions>>>,
}

impl SwappingService {
    fn new(fail_prompt: bool) -> Result<Self, Box<dyn std::error::Error>> {
        let mut double = ContractDouble::new();
        let connected = double.poll_frame()?;
        while !matches!(double.poll_frame()?, FramePoll::Idle) {}
        Ok(Self {
            double: Arc::new(Mutex::new(double)),
            connected,
            health: ProductHealth::new(1, "grapt-test", "test-build", "boot-1")?,
            fail_prompt: Arc::new(AtomicBool::new(fail_prompt)),
            subscriptions: Arc::new(AtomicUsize::new(0)),
            watched: Arc::new(Mutex::new(Vec::new())),
        })
    }
}

#[derive(Debug)]
struct SwappingCommands {
    double: Arc<Mutex<ContractDouble>>,
    fail_prompt: Arc<AtomicBool>,
}

impl Transport for SwappingCommands {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        if request.operation() == Operation::Session(SessionOperation::Prompt)
            && self.fail_prompt.load(Ordering::Acquire)
        {
            return Ok(WireResponse {
                status: 400,
                body: br#"{"error":{"message":"provider credentials rejected"}}"#.to_vec(),
            });
        }
        // A poisoned double means an earlier panic already failed the test.
        let Ok(mut guard) = self.double.lock() else {
            return Err(TransportError::Io {
                reason: "the service double was poisoned".into(),
            });
        };
        guard.call(request)
    }
}

impl Connection for SwappingCommands {
    fn poll_frame(&mut self) -> Result<FramePoll, TransportError> {
        Ok(FramePoll::Idle)
    }
    fn resubscribe(&mut self) {}
    fn subscribed(&self) -> bool {
        true
    }
}

impl Commands for SwappingCommands {
    fn peer(&self) -> Result<Box<dyn Commands>, TransportError> {
        Ok(Box::new(Self {
            double: Arc::clone(&self.double),
            fail_prompt: Arc::clone(&self.fail_prompt),
        }))
    }
    fn verify_pinned(&self) -> Result<(), TransportError> {
        Ok(())
    }
}

#[derive(Debug)]
struct StreamSignal {
    closed: Mutex<bool>,
    wake: Condvar,
}

#[derive(Debug)]
struct StreamCancel(Arc<StreamSignal>);

impl Drop for StreamCancel {
    fn drop(&mut self) {
        if let Ok(mut closed) = self.0.closed.lock() {
            *closed = true;
        }
        self.0.wake.notify_all();
    }
}

#[derive(Debug)]
struct SwappingEvents {
    subscriptions: Arc<AtomicUsize>,
    watched_log: Arc<Mutex<Vec<WatchedSessions>>>,
    watched: WatchedSessions,
    connected: FramePoll,
    subscribed: bool,
    connected_sent: bool,
    signal: Arc<StreamSignal>,
}

impl Events for SwappingEvents {
    fn adopt_watched(&mut self, watched: WatchedSessions) {
        self.watched = watched;
    }
    fn resume_from(&mut self, _token: Option<ResumeToken>) {}
    fn subscribe(&mut self) {
        self.subscribed = true;
        self.subscriptions.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut log) = self.watched_log.lock() {
            log.push(self.watched.clone());
        }
    }
    fn subscribed(&self) -> bool {
        self.subscribed
    }
    fn refusal(&mut self) -> Option<TransportError> {
        None
    }
    fn stream_binding(&self) -> Option<StreamBinding> {
        None
    }
    fn wait_frame(&mut self) -> Result<FramePoll, TransportError> {
        if !self.connected_sent {
            self.connected_sent = true;
            return Ok(self.connected.clone());
        }
        // A poisoned signal ends the stream like a close.
        let Ok(mut closed) = self.signal.closed.lock() else {
            return Ok(FramePoll::Closed);
        };
        while !*closed {
            let Ok(next) = self.signal.wake.wait(closed) else {
                return Ok(FramePoll::Closed);
            };
            closed = next;
        }
        Ok(FramePoll::Closed)
    }
    fn cancellation(&self) -> Result<Option<Cancel>, TransportError> {
        Ok(Some(Box::new(StreamCancel(Arc::clone(&self.signal)))))
    }
}

impl Service for SwappingService {
    fn attach(&self, _limits: Limits) -> Result<Attached, AttachError> {
        Ok(Attached {
            commands: Box::new(SwappingCommands {
                double: Arc::clone(&self.double),
                fail_prompt: Arc::clone(&self.fail_prompt),
            }),
            events: Box::new(SwappingEvents {
                subscriptions: Arc::clone(&self.subscriptions),
                watched_log: Arc::clone(&self.watched),
                watched: WatchedSessions::default(),
                connected: self.connected.clone(),
                subscribed: false,
                connected_sent: false,
                signal: Arc::new(StreamSignal {
                    closed: Mutex::new(false),
                    wake: Condvar::new(),
                }),
            }),
            health: self.health.clone(),
        })
    }
}

fn take_until(
    backend: &Backend,
    ready: &mpsc::Receiver<()>,
    mut predicate: impl FnMut(&crate::backend::Update) -> bool,
) -> Result<crate::backend::Update, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(update) = backend.take_update() {
            let update = update?;
            if predicate(&update) {
                return Ok(update);
            }
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for backend update".into());
        }
        let _ = ready.recv_timeout(remaining.min(Duration::from_millis(20)));
    }
}

fn start_fresh_session_backend(
    service: Arc<SwappingService>,
) -> Result<
    (crate::backend::driver::Running, mpsc::Receiver<()>, Profile),
    Box<dyn std::error::Error>,
> {
    let profile = Profile::new()?;
    let mut config = profile.config()?;
    config.session = None;
    config.directory = Some("/work/project-a".into());
    config.service = Some(service);
    let (ui_wake, ui_ready) = mpsc::sync_channel(16);
    let backend = Backend::start(config, ui_wake)?;
    // Wait for startup attachment & catalog load (New session, no session selected).
    let initial = take_until(&backend, &ui_ready, |update| {
        update.startup.can_submit() && update.selected.is_none()
    })?;
    let agent = initial
        .catalog
        .roster
        .as_ref()
        .and_then(|rows| rows.first())
        .map(|row| row.id.clone());
    if let Some(agent) = agent {
        send_tracked(&backend, Command::ChooseAgent(agent))?;
        let models = take_until(&backend, &ui_ready, |update| {
            update.catalog.models.is_some()
        })?;
        if let Some(model) = models
            .catalog
            .models
            .as_ref()
            .and_then(|rows| rows.first())
            .cloned()
        {
            send_tracked(&backend, Command::Model(model))?;
        }
    }
    if !initial.prompt_ready {
        let _ready = take_until(&backend, &ui_ready, |update| {
            update.prompt_ready && update.selected.is_none()
        })?;
    }
    Ok((backend, ui_ready, profile))
}

#[test]
fn a_blocked_attachment_cannot_hold_quit_or_subscribe_after_it() -> TestResult {
    #[derive(Debug)]
    struct Blocked {
        service: SwappingService,
        entered: mpsc::SyncSender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl Service for Blocked {
        fn attach(&self, limits: Limits) -> Result<Attached, AttachError> {
            let _ = self.entered.try_send(());
            if let Ok(gate) = self.release.lock() {
                let _ = gate.recv_timeout(Duration::from_secs(10));
            }
            self.service.attach(limits)
        }
    }

    let (entered, started) = mpsc::sync_channel(1);
    let (release, gate) = mpsc::channel();
    let blocked = Arc::new(Blocked {
        service: SwappingService::new(false)?,
        entered,
        release: Mutex::new(gate),
    });
    let profile = Profile::new()?;
    let mut config = profile.config()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    config.runtime = Some(runtime.handle().clone());
    config.service = Some(blocked.clone());
    let (wake, ui) = mpsc::sync_channel(1);
    let backend = Backend::start(config, wake)?;
    started.recv_timeout(Duration::from_secs(5))?;
    let before = Instant::now();
    drop(backend);
    assert!(before.elapsed() < Duration::from_secs(2));
    drop(runtime);
    release.send(())?;
    assert_eq!(
        ui.recv_timeout(Duration::from_secs(3)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert_eq!(blocked.service.subscriptions.load(Ordering::Acquire), 0);
    Ok(())
}

#[test]
fn dropping_the_interface_stops_the_protocol_even_with_live_senders() -> TestResult {
    let service = Arc::new(SwappingService::new(false)?);
    let (backend, _ready, _profile) = start_fresh_session_backend(service)?;
    let wake = backend.wake.clone();
    let commands = backend.commands.clone();
    // Queue the same out-of-band quit as PanicClose, with no separate
    // wake before drop. The protocol must consume it on the final wake.
    let (reply, answered) = mpsc::sync_channel(1);
    backend.updates.request_quit(reply)?;
    drop(backend);
    answered.recv_timeout(Duration::from_secs(1))??;
    assert!(matches!(
        wake.try_send(()),
        Err(mpsc::TrySendError::Disconnected(()))
    ));
    assert!(commands
        .send((crate::backend::CommandId::TEST, Command::Models))
        .is_err());
    Ok(())
}

#[test]
fn first_prompt_on_new_session_survives_watch_session_stream_swap() -> TestResult {
    let service = Arc::new(SwappingService::new(false)?);
    let (backend, ui_ready, _profile) = start_fresh_session_backend(Arc::clone(&service))?;
    let submit = send_tracked(&backend, Command::Submit("Hi".into()))?;
    let settled = take_until(&backend, &ui_ready, |update| {
        update.outcomes.iter().any(|item| item.id == submit)
    })?;
    let outcome = settled
        .outcomes
        .iter()
        .find(|item| item.id == submit)
        .ok_or("missing submit outcome")?;
    let Outcome::Submission(text, SubmissionSettlement::Accepted(session), true) = &outcome.outcome
    else {
        return Err(format!(
            "expected Accepted first prompt, got {:?} (status: {})",
            outcome.outcome, settled.status
        )
        .into());
    };
    assert_eq!(text, "Hi");
    assert_eq!(settled.selected.as_ref(), Some(session));
    assert_eq!(settled.status, "Connected");
    // The real stream swap fired: first unnamed, then bound to the new Session.
    assert!(
        service.subscriptions.load(Ordering::Acquire) >= 2,
        "expected stream replacement on watch_session"
    );
    let guard = service
        .double
        .lock()
        .map_err(|_| "the service double was poisoned")?;
    assert_eq!(guard.user_inputs(session).len(), 1);
    Ok(())
}

#[test]
fn refused_first_prompt_after_session_create_keeps_notice_and_binds_for_retry() -> TestResult {
    let service = Arc::new(SwappingService::new(true)?);
    let (backend, ui_ready, _profile) = start_fresh_session_backend(Arc::clone(&service))?;
    let mut ui = Ui::new(false);
    ui.input.sending.start("Hi".into());
    ui.input.pending = Some("Hi".into());
    let submit = send_tracked(&backend, Command::Submit("Hi".into()))?;
    let settled = take_until(&backend, &ui_ready, |update| {
        update.outcomes.iter().any(|item| item.id == submit)
    })?;
    let outcome = settled
        .outcomes
        .iter()
        .find(|item| item.id == submit)
        .ok_or("missing submit outcome")?;
    let Outcome::Submission(text, SubmissionSettlement::Refused(Some(session)), true) =
        &outcome.outcome
    else {
        return Err(format!(
            "expected Refused(Some(session)) after 503, got {:?} (status: {})",
            outcome.outcome, settled.status
        )
        .into());
    };
    assert_eq!(text, "Hi");
    assert_eq!(settled.selected.as_ref(), Some(session));
    // Reconnecting the stream must never wipe the real refusal notice.
    assert!(
        settled.status.contains("provider credentials rejected") || settled.status.contains("400"),
        "expected refusal notice to survive stream swap, got {:?}",
        settled.status
    );
    // Applying the update on the UI thread binds the refused prompt to the
    // newly created Session instead of locking it as "typed before a Session existed".
    ui.input.sending.observe(settled.selected.clone());
    crate::deliver(&mut ui, settled.outcomes, true);
    assert!(!ui.input.sending.held_unbound());
    assert!(!ui.input.sending.held_elsewhere());
    assert!(ui.input.sending.resume());
    assert_eq!(ui.input.sending.next().as_deref(), Some("Hi"));
    Ok(())
}
