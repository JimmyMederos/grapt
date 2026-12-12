//! Off-thread StateEngine bridge: the projects StateEngine knows, the one the
//! workspace belongs to, and that project's seats across harnesses.
//!
//! Every `se` call runs on this bridge's own thread, never the render, input
//! or protocol loop, through the shared host Grapt starts. A host that is
//! disabled, absent or failing leaves an empty, unavailable snapshot.
use std::{
    path::{Path, PathBuf},
    sync::{mpsc::SyncSender, Arc, Condvar, Mutex, MutexGuard, PoisonError},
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
    /// What became of the latest message sent to the seat.
    pub notice: Option<SendNotice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SendNotice {
    Sent,
    Refused(String),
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
    SendSeatMessage {
        project_id: String,
        agent_id: String,
        text: String,
    },
}

/// A message waiting for the worker to send it.
struct Outgoing {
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
    answer: Option<StateEngineSnapshot>,
    closed: bool,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.0.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Finds the `se` command to run; `None` while StateEngine is unavailable.
/// It runs on the worker's one long-lived runtime, so work a host start
/// leaves running (a timed-out start's cleanup) keeps that runtime.
type Locate = Box<dyn FnMut(&tokio::runtime::Runtime) -> Option<PathBuf> + Send>;

/// Single-worker StateEngine bridge owned by the backend driver.
pub(super) struct StateEngineBridge {
    wake: SyncSender<()>,
    shared: Option<Shared>,
    locate: Option<Locate>,
    observed: Option<Option<String>>,
    current: StateEngineSnapshot,
    own_seat: Option<String>,
}

impl StateEngineBridge {
    /// A bridge that runs the host Grapt shares with every other surface.
    pub(super) fn new(wake: SyncSender<()>) -> Self {
        let own_seat = std::env::var(OWN_SEAT_VARIABLE)
            .ok()
            .filter(|id| parse::plain_id(id));
        Self::with_locate(wake, Box::new(shared_host), own_seat)
    }

    fn with_locate(wake: SyncSender<()>, locate: Locate, own_seat: Option<String>) -> Self {
        Self {
            wake,
            shared: None,
            locate: Some(locate),
            observed: None,
            current: StateEngineSnapshot::default(),
            own_seat,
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

    pub(super) fn request(&mut self, request: StateEngineRequest) {
        self.submit(|state| {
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
                    project_id,
                    agent_id,
                    text,
                } => {
                    if state.sends.len() < 8 {
                        state.sends.push(Outgoing {
                            project_id,
                            agent_id,
                            text,
                        });
                    }
                }
            }
        });
    }

    /// Collect a finished refresh; `true` when what the TUI shows changed.
    pub(super) fn poll(&mut self) -> bool {
        let Some(shared) = &self.shared else {
            return false;
        };
        let Some(mut answer) = lock(shared).answer.take() else {
            return false;
        };
        if answer.available {
            answer.own_seat.clone_from(&self.own_seat);
        }
        if answer == self.current {
            return false;
        }
        self.current = answer;
        true
    }

    pub(super) fn current(&self) -> StateEngineSnapshot {
        self.current.clone()
    }

    fn submit(&mut self, change: impl FnOnce(&mut State)) {
        let Some(shared) = self.ensure_worker() else {
            return;
        };
        let mut state = lock(&shared);
        if state.closed {
            return;
        }
        change(&mut state);
        drop(state);
        shared.1.notify_one();
    }

    fn ensure_worker(&mut self) -> Option<Shared> {
        if let Some(shared) = &self.shared {
            return Some(Arc::clone(shared));
        }
        let locate = self.locate.take()?;
        let shared = Shared::default();
        let worker = Arc::clone(&shared);
        let wake = self.wake.clone();
        std::thread::Builder::new()
            .name("tui-r-stateengine".into())
            .spawn(move || work(&worker, &wake, locate))
            .ok()?;
        self.shared = Some(Arc::clone(&shared));
        Some(shared)
    }
}

impl Drop for StateEngineBridge {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            lock(shared).closed = true;
            shared.1.notify_all();
        }
    }
}

/// Production locate: ensure the shared host is up and run its `se`.
fn shared_host(runtime: &tokio::runtime::Runtime) -> Option<PathBuf> {
    usable(runtime.block_on(grapt_cli::stateengine_runtime::ensure_running()))
}

/// The `se` worth querying after a start. A start that outlived its allowance
/// may still bring the host up, so its command stays in use; later reads
/// succeed once the host is ready.
fn usable(status: grapt_cli::stateengine_runtime::StateEngineRuntimeStatus) -> Option<PathBuf> {
    use grapt_cli::stateengine_runtime::{StateEngineRuntimeStatus, Unavailable};
    match status {
        StateEngineRuntimeStatus::Ready(ready) => Some(ready.binary.path),
        StateEngineRuntimeStatus::Unavailable(Unavailable::TimedOut { binary }) => {
            Some(binary.path)
        }
        StateEngineRuntimeStatus::Unavailable(
            Unavailable::NotInstalled
            | Unavailable::BundledUnresolved(_)
            | Unavailable::Spawn { .. }
            | Unavailable::Failed { .. }
            | Unavailable::Unrecognized { .. },
        )
        | StateEngineRuntimeStatus::Disabled(_) => None,
    }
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
    let mut state = lock(shared);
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
            let (next, timeout) = shared
                .1
                .wait_timeout(state, every)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            if timeout.timed_out() {
                break;
            }
        } else {
            state = shared.1.wait(state).unwrap_or_else(PoisonError::into_inner);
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

fn work(shared: &Shared, wake: &SyncSender<()>, mut locate: Locate) {
    // One runtime for the worker's life: tasks a host start leaves behind
    // (draining a timed-out start and holding its installation guard) keep
    // running on it instead of dying with a throwaway runtime.
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let mut binary = None;
    let mut view = None;
    while let Some(job) = next_job(shared) {
        if binary.is_none() {
            binary = locate(&runtime);
        }
        let snapshot = match &binary {
            Some(se) => runtime.block_on(round(se, job, &mut view)),
            None => StateEngineSnapshot {
                seat_view: job.viewing.map(|(project_id, agent_id)| SeatTranscript {
                    project_id,
                    agent_id,
                    error: Some("StateEngine is not running".into()),
                    ..SeatTranscript::default()
                }),
                ..StateEngineSnapshot::default()
            },
        };
        let mut state = lock(shared);
        if state.closed {
            return;
        }
        state.answer = Some(snapshot);
        drop(state);
        let _ = wake.try_send(());
    }
}

/// Stops, then messages, then fresh status, then the viewed seat's history.
async fn round(se: &Path, job: Job, view: &mut Option<SeatTranscript>) -> StateEngineSnapshot {
    for (project, agent) in &job.stops {
        stop(se, project, agent).await;
    }
    let mut sent = Vec::with_capacity(job.sends.len());
    for outgoing in &job.sends {
        sent.push((outgoing.agent_id.clone(), send(se, outgoing).await));
    }
    let mut snapshot = refresh(se, job.directory.as_deref()).await;
    *view = match job.viewing {
        Some((project_id, agent_id)) => {
            let previous = view
                .take()
                .filter(|seen| seen.project_id == project_id && seen.agent_id == agent_id);
            let mut next = read_seat(se, project_id, agent_id, previous, &snapshot.seats).await;
            // The latest outcome of a message to this seat; others are not shown here.
            if let Some((_, notice)) = sent.into_iter().rev().find(|(to, _)| *to == next.agent_id) {
                next.notice = Some(notice);
            }
            Some(next)
        }
        None => None,
    };
    snapshot.seat_view = view.clone();
    snapshot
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
async fn send(se: &Path, outgoing: &Outgoing) -> SendNotice {
    if !(parse::plain_id(&outgoing.project_id) && parse::plain_id(&outgoing.agent_id)) {
        return SendNotice::Refused("the seat id is not one StateEngine issues".into());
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
        Ok(_) => SendNotice::Sent,
        Err(error) => SendNotice::Refused(error.to_string()),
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
    }
}

#[cfg(all(test, unix))]
mod tests;
