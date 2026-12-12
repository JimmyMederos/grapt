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

mod parse;
pub(crate) use parse::{ProjectRow, Seat, SeatActivity};

/// How long one `se` status read may take.
const QUERY_ALLOWANCE: Duration = Duration::from_secs(5);
/// How long `se stop` may take: a seat shuts down gracefully before it ends.
const STOP_ALLOWANCE: Duration = Duration::from_secs(15);
/// The seat identity StateEngine gives a process it launched.
const OWN_SEAT_VARIABLE: &str = "STATEENGINE_AGENT_ID";
/// How often a known workspace's seats are refreshed while the bridge idles.
const REFRESH_EVERY: Duration = Duration::from_secs(10);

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
}

#[derive(Default)]
struct State {
    directory: Option<String>,
    refresh: bool,
    stops: Vec<(String, String)>,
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
            if let StateEngineRequest::StopSeat {
                project_id,
                agent_id,
            } = request
            {
                // A handful of stops can wait; more is a stuck host.
                if state.stops.len() < 16 {
                    state.stops.push((project_id, agent_id));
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
    loop {
        let (directory, stops) = {
            let mut state = lock(shared);
            loop {
                if state.closed {
                    return;
                }
                if state.refresh || !state.stops.is_empty() {
                    break;
                }
                let idle = state.directory.is_some();
                if idle {
                    let (next, timeout) = shared
                        .1
                        .wait_timeout(state, REFRESH_EVERY)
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
            (state.directory.clone(), std::mem::take(&mut state.stops))
        };
        if binary.is_none() {
            binary = locate(&runtime);
        }
        let snapshot = match &binary {
            Some(se) => runtime.block_on(async {
                for (project, agent) in &stops {
                    stop(se, project, agent).await;
                }
                refresh(se, directory.as_deref()).await
            }),
            None => StateEngineSnapshot::default(),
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
    }
}

#[cfg(all(test, unix))]
mod tests;
