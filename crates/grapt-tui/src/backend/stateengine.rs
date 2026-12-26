//! Off-thread StateEngine bridge: the projects StateEngine knows, the one the
//! workspace belongs to, and that project's seats across harnesses.
//!
//! Every `se` call runs on this bridge's own thread, never the render, input
//! or protocol loop, through the shared host Grapt starts. A host that is
//! disabled, absent or failing leaves an empty, unavailable snapshot.
use std::{
    collections::{BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{mpsc::SyncSender, Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

mod history;
mod parse;
pub(crate) use history::{Role, SeatEntry, ToolOutcome};
pub(crate) use parse::{ProjectRow, Seat, SeatActivity};

/// How long one `se` status read may take.
const QUERY_ALLOWANCE: Duration = Duration::from_secs(5);
/// How long `se stop` may take: a seat shuts down gracefully before it ends.
const STOP_ALLOWANCE: Duration = Duration::from_secs(15);
/// The seat identity StateEngine gives a process it launched.
const OWN_SEAT_VARIABLE: &str = "STATEENGINE_AGENT_ID";
/// How often a known workspace's seats are refreshed while the bridge idles.
const REFRESH_EVERY: Duration = Duration::from_secs(10);
/// How often a seat being viewed is re-read.
const VIEW_EVERY: Duration = Duration::from_secs(3);
/// How long `se msg send` may take.
const SEND_ALLOWANCE: Duration = Duration::from_secs(15);
/// How many recent history events a seat view reads.
const HISTORY_EVENTS: &str = "40";
/// How many messages may wait to be sent; the TUI holds no more in flight.
pub(crate) const SEND_QUEUE: usize = 8;
/// How many recent send outcomes the snapshot carries, comfortably more than
/// can be in flight, so the TUI sees each before it ages out.
const RECENT_SENDS: usize = 4 * SEND_QUEUE;

/// What the TUI shows of StateEngine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StateEngineSnapshot {
    /// Whether a host answered at all; without one there is nothing to show.
    pub available: bool,
    pub projects: Vec<ProjectRow>,
    /// The registered project whose root holds the workspace.
    pub active_project: Option<ProjectRow>,
    /// The active project's seats.
    pub seats: Vec<Seat>,
    /// The seat this interface itself runs as, when StateEngine launched it.
    pub own_seat: Option<String>,
    /// The seat the TUI is viewing, with its recent history.
    pub seat_view: Option<SeatTranscript>,
    /// What became of the latest messages sent to seats, oldest first.
    pub sent: Vec<SendOutcome>,
}

/// One seat's recent conversation, read from StateEngine's history.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SeatTranscript {
    pub project_id: String,
    pub agent_id: String,
    /// The seat as the project status last listed it; absent until it does.
    pub seat: Option<Seat>,
    pub entries: Vec<SeatEntry>,
    /// Why the latest history read failed; the entries are the last good read.
    pub error: Option<String>,
}

/// Why StateEngine did not take a seat message.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SendRefusal {
    #[error("the seat id is not one StateEngine issues")]
    ForeignId,
    #[error("too many messages are still sending")]
    Backlog,
    #[error("the StateEngine bridge is not running")]
    NoBridge,
    #[error("StateEngine is not running")]
    Unavailable,
    /// StateEngine answered with an error, in its own words.
    #[error("{0}")]
    Refused(String),
}

/// The settled result of one [`StateEngineRequest::SendSeatMessage`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SendOutcome {
    pub send_id: u64,
    /// `Err` names why StateEngine did not take the message.
    pub result: Result<(), SendRefusal>,
}

/// Work the TUI asks of the bridge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StateEngineRequest {
    /// Re-read projects and the active project's seats now.
    Refresh,
    /// Stop one seat, then refresh.
    StopSeat {
        project_id: String,
        agent_id: String,
    },
    /// Read one seat's history now and keep it current while viewed.
    ViewSeat {
        project_id: String,
        agent_id: String,
    },
    /// Stop following the viewed seat.
    CloseSeatView,
    /// Send `text` to a seat as a direct message, then re-read its history.
    /// Every send settles as one [`SendOutcome`] carrying `send_id`.
    SendSeatMessage {
        send_id: u64,
        project_id: String,
        agent_id: String,
        text: String,
    },
}

/// A message waiting for the worker to send it.
struct Outgoing {
    send_id: u64,
    project_id: String,
    agent_id: String,
    text: String,
}

#[derive(Default)]
struct State {
    directory: Option<String>,
    refresh: bool,
    stops: Vec<(String, String)>,
    /// The `(project, seat)` being viewed.
    viewing: Option<(String, String)>,
    sends: Vec<Outgoing>,
    /// Send outcomes the bridge has not collected yet.
    outcomes: Vec<SendOutcome>,
    answer: Option<StateEngineSnapshot>,
    closed: bool,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

/// The shared state, or `None` once a thread panicked while holding it: the
/// bridge then fails closed, taking no work and publishing nothing more.
fn lock(shared: &Shared) -> Option<MutexGuard<'_, State>> {
    shared.0.lock().ok()
}

/// Finds the `se` command to run; `None` while StateEngine is unavailable.
/// It runs on the worker's one long-lived runtime, so work a host start
/// leaves running (a timed-out start's cleanup) keeps that runtime.
type Lookup = std::pin::Pin<Box<dyn std::future::Future<Output = Option<PathBuf>> + Send>>;
type Locate = Box<dyn FnMut() -> Lookup + Send>;

/// Single-worker StateEngine bridge owned by the backend driver.
pub(super) struct StateEngineBridge {
    wake: SyncSender<()>,
    shared: Option<Shared>,
    worker: Option<crate::worker_runtime::Worker>,
    runtime: Option<tokio::runtime::Handle>,
    locate: Option<Locate>,
    observed: Option<Option<String>>,
    current: StateEngineSnapshot,
    own_seat: Option<String>,
    /// Every send outcome collected, newest last, at most [`RECENT_SENDS`].
    recent: VecDeque<SendOutcome>,
    /// Outcomes settled since the last publish.
    unpublished: bool,
    /// Sends handed to the worker and not settled yet. The bridge keeps them
    /// itself, so they can still be answered if the shared state is lost.
    in_flight: BTreeSet<u64>,
    /// The shared state was poisoned: the bridge is gone for good.
    poisoned: bool,
}

impl StateEngineBridge {
    /// A bridge that runs the host Grapt shares with every other surface.
    pub(super) fn new(wake: SyncSender<()>, runtime: Option<tokio::runtime::Handle>) -> Self {
        let own_seat = std::env::var(OWN_SEAT_VARIABLE)
            .ok()
            .filter(|id| parse::plain_id(id));
        let mut bridge = Self::with_locate(wake, Box::new(shared_host), own_seat);
        bridge.runtime = runtime;
        bridge
    }

    fn with_locate(wake: SyncSender<()>, locate: Locate, own_seat: Option<String>) -> Self {
        Self {
            wake,
            shared: None,
            worker: None,
            runtime: None,
            locate: Some(locate),
            observed: None,
            current: StateEngineSnapshot::default(),
            own_seat,
            recent: VecDeque::new(),
            unpublished: false,
            in_flight: BTreeSet::new(),
            poisoned: false,
        }
    }

    /// Follow the workspace directory; a change refreshes off-thread.
    pub(super) fn observe(&mut self, directory: Option<&str>) {
        if self.observed.as_ref().map(Option::as_deref) == Some(directory) {
            return;
        }
        self.observed = Some(directory.map(str::to_owned));
        self.submit(|state| {
            state.directory = directory.map(str::to_owned);
            state.refresh = true;
        });
    }

    /// Queue `request`. A message that cannot be queued settles at once as
    /// refused, so no send ever goes unanswered.
    pub(super) fn request(&mut self, request: StateEngineRequest) {
        let send_id = match &request {
            StateEngineRequest::SendSeatMessage { send_id, .. } => Some(*send_id),
            StateEngineRequest::Refresh
            | StateEngineRequest::StopSeat { .. }
            | StateEngineRequest::ViewSeat { .. }
            | StateEngineRequest::CloseSeatView => None,
        };
        let queued = self.submit(|state| {
            state.refresh = true;
            // A handful of stops or messages can wait; more is a stuck host.
            match request {
                StateEngineRequest::Refresh => {}
                StateEngineRequest::StopSeat {
                    project_id,
                    agent_id,
                } => {
                    if state.stops.len() < 16 {
                        state.stops.push((project_id, agent_id));
                    }
                }
                StateEngineRequest::ViewSeat {
                    project_id,
                    agent_id,
                } => state.viewing = Some((project_id, agent_id)),
                StateEngineRequest::CloseSeatView => state.viewing = None,
                StateEngineRequest::SendSeatMessage {
                    send_id,
                    project_id,
                    agent_id,
                    text,
                } => {
                    if state.sends.len() < SEND_QUEUE {
                        state.sends.push(Outgoing {
                            send_id,
                            project_id,
                            agent_id,
                            text,
                        });
                    } else {
                        state.outcomes.push(SendOutcome {
                            send_id,
                            result: Err(SendRefusal::Backlog),
                        });
                    }
                }
            }
        });
        match (send_id, queued) {
            (Some(send_id), true) => {
                self.in_flight.insert(send_id);
            }
            (Some(send_id), false) => self.settle(vec![SendOutcome {
                send_id,
                result: Err(SendRefusal::NoBridge),
            }]),
            (None, _) => {}
        }
    }

    /// Record send outcomes in what the TUI is shown.
    fn settle(&mut self, outcomes: Vec<SendOutcome>) {
        if outcomes.is_empty() {
            return;
        }
        self.unpublished = true;
        for outcome in outcomes {
            self.in_flight.remove(&outcome.send_id);
            if self.recent.len() == RECENT_SENDS {
                self.recent.pop_front();
            }
            self.recent.push_back(outcome);
        }
        self.current.sent = self.recent.iter().cloned().collect();
    }

    /// Collect a finished refresh; `true` when what the TUI shows changed.
    pub(super) fn poll(&mut self) -> bool {
        let Some(shared) = &self.shared else {
            return std::mem::take(&mut self.unpublished);
        };
        let (answer, outcomes) = match lock(shared) {
            Some(mut state) => (state.answer.take(), std::mem::take(&mut state.outcomes)),
            None => {
                // The worker can never answer now: refuse what it still held
                // and show StateEngine as unavailable.
                if !self.poisoned {
                    self.poisoned = true;
                    self.current.available = false;
                    self.unpublished = true;
                }
                let lost = std::mem::take(&mut self.in_flight)
                    .into_iter()
                    .map(|send_id| SendOutcome {
                        send_id,
                        result: Err(SendRefusal::NoBridge),
                    })
                    .collect();
                (None, lost)
            }
        };
        self.settle(outcomes);
        let mut changed = std::mem::take(&mut self.unpublished);
        if let Some(mut answer) = answer {
            if answer.available {
                answer.own_seat.clone_from(&self.own_seat);
            }
            answer.sent = std::mem::take(&mut self.current.sent);
            changed |= answer != self.current;
            self.current = answer;
        }
        changed
    }

    pub(super) fn current(&self) -> StateEngineSnapshot {
        self.current.clone()
    }

    /// Apply `change` for the worker; `false` when no worker can take it.
    fn submit(&mut self, change: impl FnOnce(&mut State)) -> bool {
        let Some(shared) = self.ensure_worker() else {
            return false;
        };
        let Some(mut state) = lock(&shared) else {
            return false;
        };
        if state.closed {
            return false;
        }
        change(&mut state);
        drop(state);
        shared.1.notify_one();
        true
    }

    fn ensure_worker(&mut self) -> Option<Shared> {
        if let Some(shared) = &self.shared {
            return Some(Arc::clone(shared));
        }
        let locate = self.locate.take()?;
        let runtime = self.runtime.take();
        let shared = Shared::default();
        let worker = Arc::clone(&shared);
        let wake = self.wake.clone();
        self.worker = Some(
            crate::worker_runtime::Worker::spawn("tui-r-stateengine", move |stop| {
                work(&worker, &wake, locate, runtime, stop)
            })
            .ok()?,
        );
        self.shared = Some(Arc::clone(&shared));
        Some(shared)
    }
}

impl Drop for StateEngineBridge {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            if let Some(mut state) = lock(shared) {
                state.closed = true;
            }
            shared.1.notify_all();
        }
        // Wake an idle worker before cancelling and joining an active round.
        drop(self.worker.take());
    }
}

/// Production locate: this installation's `se`, for queries to a host that
/// `grapt code` started once its profile was trusted. The interface itself
/// never starts one: a profile it opens may not be trusted.
fn shared_host() -> Lookup {
    Box::pin(async {
        grapt_cli::stateengine_runtime::located_binary()
            .await
            .map(|binary| binary.path)
    })
}

/// One round of work the worker took from the bridge.
struct Job {
    directory: Option<String>,
    stops: Vec<(String, String)>,
    sends: Vec<Outgoing>,
    viewing: Option<(String, String)>,
}

/// Wait for a request or the next periodic refresh; `None` once closed. A
/// viewed seat is re-read more often than the idle project status.
fn next_job(shared: &Shared) -> Option<Job> {
    let mut state = lock(shared)?;
    loop {
        if state.closed {
            return None;
        }
        if state.refresh || !state.stops.is_empty() || !state.sends.is_empty() {
            break;
        }
        let every = if state.viewing.is_some() {
            VIEW_EVERY
        } else {
            REFRESH_EVERY
        };
        if state.directory.is_some() || state.viewing.is_some() {
            let (next, timeout) = shared.1.wait_timeout(state, every).ok()?;
            state = next;
            if timeout.timed_out() {
                break;
            }
        } else {
            state = shared.1.wait(state).ok()?;
        }
    }
    state.refresh = false;
    Some(Job {
        directory: state.directory.clone(),
        stops: std::mem::take(&mut state.stops),
        sends: std::mem::take(&mut state.sends),
        viewing: state.viewing.clone(),
    })
}

fn work(
    shared: &Shared,
    wake: &SyncSender<()>,
    mut locate: Locate,
    runtime: Option<tokio::runtime::Handle>,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    // One runtime for the worker's life: tasks a host start leaves behind
    // (draining a timed-out start and holding its installation guard) keep
    // running on it instead of dying with a throwaway runtime.
    let Ok(runtime) = crate::worker_runtime::WorkerRuntime::new(runtime) else {
        return;
    };
    let mut binary = None;
    let mut view = None;
    while let Some(job) = next_job(shared) {
        let result = runtime.block_on(async {
            tokio::select! {
                biased;
                _ = &mut stop => None,
                answer = async {
                    if binary.is_none() {
                        binary = locate().await;
                    }
                    match &binary {
                        Some(se) => round(se, job, &mut view).await,
                        None => unavailable(job),
                    }
                } => Some(answer),
            }
        });
        let Some((snapshot, outcomes)) = result else {
            return;
        };
        let Some(mut state) = lock(shared) else {
            return;
        };
        if state.closed {
            return;
        }
        state.outcomes.extend(outcomes);
        state.answer = Some(snapshot);
        drop(state);
        let _ = wake.try_send(());
    }
}

/// A round with no `se` to run: every queued message is refused by name.
fn unavailable(job: Job) -> (StateEngineSnapshot, Vec<SendOutcome>) {
    const REASON: &str = "StateEngine is not running";
    let snapshot = StateEngineSnapshot {
        seat_view: job.viewing.map(|(project_id, agent_id)| SeatTranscript {
            project_id,
            agent_id,
            error: Some(REASON.into()),
            ..SeatTranscript::default()
        }),
        ..StateEngineSnapshot::default()
    };
    let outcomes = job
        .sends
        .into_iter()
        .map(|outgoing| SendOutcome {
            send_id: outgoing.send_id,
            result: Err(SendRefusal::Unavailable),
        })
        .collect();
    (snapshot, outcomes)
}

/// Stops, then messages, then fresh status, then the viewed seat's history.
async fn round(
    se: &Path,
    job: Job,
    view: &mut Option<SeatTranscript>,
) -> (StateEngineSnapshot, Vec<SendOutcome>) {
    for (project, agent) in &job.stops {
        stop(se, project, agent).await;
    }
    let mut outcomes = Vec::with_capacity(job.sends.len());
    for outgoing in &job.sends {
        outcomes.push(SendOutcome {
            send_id: outgoing.send_id,
            result: send(se, outgoing).await,
        });
    }
    let mut snapshot = refresh(se, job.directory.as_deref()).await;
    *view = match job.viewing {
        Some((project_id, agent_id)) => {
            let previous = view
                .take()
                .filter(|seen| seen.project_id == project_id && seen.agent_id == agent_id);
            Some(read_seat(se, project_id, agent_id, previous, &snapshot.seats).await)
        }
        None => None,
    };
    snapshot.seat_view = view.clone();
    (snapshot, outcomes)
}

/// Re-read a seat's history, keeping the last good entries when a read fails.
async fn read_seat(
    se: &Path,
    project_id: String,
    agent_id: String,
    previous: Option<SeatTranscript>,
    seats: &[Seat],
) -> SeatTranscript {
    let mut transcript = previous.unwrap_or_else(|| SeatTranscript {
        project_id: project_id.clone(),
        agent_id: agent_id.clone(),
        ..SeatTranscript::default()
    });
    transcript.seat = seats.iter().find(|seat| seat.id == agent_id).cloned();
    if !(parse::plain_id(&project_id) && parse::plain_id(&agent_id)) {
        transcript.error = Some("StateEngine named this seat with an unusable id".into());
        return transcript;
    }
    let arguments = [
        "history",
        "--project",
        &project_id,
        "--agent",
        &agent_id,
        "--newest",
        "--limit",
        HISTORY_EVENTS,
        "--json",
    ];
    match grapt_cli::stateengine_runtime::query(se, &arguments, QUERY_ALLOWANCE).await {
        Ok(page) => {
            transcript.entries = history::entries(&page);
            transcript.error = None;
        }
        Err(error) => transcript.error = Some(error.to_string()),
    }
    transcript
}

/// Send one direct message on stdin, so its text never becomes an argument.
async fn send(se: &Path, outgoing: &Outgoing) -> Result<(), SendRefusal> {
    if !(parse::plain_id(&outgoing.project_id) && parse::plain_id(&outgoing.agent_id)) {
        return Err(SendRefusal::ForeignId);
    }
    let arguments = [
        "msg",
        "send",
        "--project",
        &outgoing.project_id,
        &outgoing.agent_id,
        "-",
        "--json",
    ];
    match grapt_cli::stateengine_runtime::query_with_stdin(
        se,
        &arguments,
        outgoing.text.as_bytes(),
        SEND_ALLOWANCE,
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(error) => Err(SendRefusal::Refused(error.to_string())),
    }
}

async fn stop(se: &Path, project: &str, agent: &str) {
    if parse::plain_id(project) && parse::plain_id(agent) {
        // A failed stop shows in the refreshed seat state that follows.
        let _ = grapt_cli::stateengine_runtime::query(
            se,
            &["stop", agent, "--project", project, "--json"],
            STOP_ALLOWANCE,
        )
        .await;
    }
}

async fn refresh(se: &Path, directory: Option<&str>) -> StateEngineSnapshot {
    let Ok(all) =
        grapt_cli::stateengine_runtime::query(se, &["status", "--all", "--json"], QUERY_ALLOWANCE)
            .await
    else {
        return StateEngineSnapshot::default();
    };
    let projects = parse::projects(&all);
    let active_project = directory.and_then(|directory| parse::owning(&projects, directory));
    let mut seats = Vec::new();
    if let Some(project) = active_project.as_ref().filter(|p| parse::plain_id(&p.id)) {
        if let Ok(status) = grapt_cli::stateengine_runtime::query(
            se,
            &["status", "--project", &project.id, "--json"],
            QUERY_ALLOWANCE,
        )
        .await
        {
            seats = parse::seats(&status);
        }
    }
    StateEngineSnapshot {
        available: true,
        projects,
        active_project,
        seats,
        own_seat: None,
        seat_view: None,
        sent: Vec::new(),
    }
}

#[cfg(all(test, unix))]
mod tests;
