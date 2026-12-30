//! Session-owned terminal resources. Tool settlements remain owned by the runtime.
//!
//! Modified by Grapt: typed session ownership, bounded reservations and
//! output capture acknowledgement; no parallel durable operation store.
#[cfg(any(windows, test))]
use super::sandbox;
#[cfg(test)]
use super::EffectTarget;
use super::{lock, path_text, shell_environment};
#[cfg(all(not(windows), test))]
use super::{mcp_call, supervise_shell};
use crate::execution_types::TerminalStopError;
use crate::process_control::{ShellOwners, GLOBAL_RESOURCES, SESSION_RESOURCES};
#[cfg(test)]
use grapt_runtime::BoundedToolInput;
use grapt_session::inbox::InboxGateway;
use grapt_store::{OsRandomIds, SystemClock};
use grapt_tools::local::terminal::state::{CleanupState, PipeState, ShellTerminal};
#[cfg(test)]
use grapt_types::ToolFailureReason;
use grapt_types::{ClockAuthority, OperationId, RealizedEnforcement, SessionId};
use std::collections::{BTreeMap, VecDeque};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Notify, OwnedSemaphorePermit, Semaphore, TryAcquireError};
mod arguments;
mod grants;
pub(super) use arguments::GrantLease;
mod command;
mod interaction;
pub(in crate::tools) use interaction::Delivery;
#[cfg(test)]
use interaction::{interrupt_note, observe, settle_spawn_failure, CONTROL_C_EXIT_CODE};
mod observed;
use grapt_tools::local::terminal::output;
mod process;
#[cfg(windows)]
pub(super) use process::{launch_path, shell_cwd, LaunchPathError};
pub(crate) mod recovery;
mod report;
mod session_stop;
mod shell_path;
pub(super) mod spawn_failure;
#[cfg(windows)]
use grapt_tools::local::terminal::shim_protocol;
#[cfg(windows)]
pub(super) use grapt_tools::local::terminal::stop;
mod supervise;
#[cfg(test)]
mod tests;
#[cfg(windows)]
pub(super) mod windows_diagnostics;
#[cfg(windows)]
use grapt_tools::local::terminal::WindowsTtyInputNormalizer;
#[cfg(windows)]
pub(super) mod windows_job;
#[cfg(windows)]
mod windows_msys;
#[cfg(windows)]
pub(super) mod windows_shim;
pub(super) use arguments::{
    permission_resource, prepare_exec, process_capability, resolved, ExecArguments, ExecSpec,
    InputLine, StdinArguments, StdinSpec,
};
#[cfg(windows)]
pub(crate) use windows_shim::shim_main;

pub(super) const EXEC_DESCRIPTION: &str = "Run cmd with optional PTY. session_id feeds write_stdin. timeout_ms: 1..86400000. shell: PATH name or absolute path. login defaults false; true loads profiles. workdir in workspace. Marks omissions. Credentials stripped. Ends process group on exit; daemons may escape. Windows msys_unconfined=true asks Once/Session consent for MSYS children.";

pub(crate) fn exec_description(environment: &shell_environment::Environment) -> String {
    format!(
        "{EXEC_DESCRIPTION} Default shell: {}. Available shells: {}.{}",
        shell_environment::host_shell(),
        shell_path::available(environment),
        if environment.sandbox().is_some() {
            " Denied write: request_sandbox_access for retry."
        } else {
            ""
        }
    )
}
pub(super) const STDIN_DESCRIPTION: &str = "Poll exec_command (empty chars) or send input. Poll 5..300s, write 250..30000ms. For dev server readiness or prompts, return_on_output=true returns on unread output (poll minimum 250ms). Avoid tight empty polls. Pass the latest output_cursor back unchanged as cursor. Handles expire on eviction/restart. Use history, never rerun. Failed/cancelled input stops process. Never replay uncertain input. Windows Ctrl-C stops the owned job without PTY. tty=true sends console Ctrl-C.";

const DRAIN_GRACE: Duration = Duration::from_secs(2);
pub(super) use grapt_tools::local::terminal::STOP_SETTLE_BOUND;

#[derive(Default)]
struct Entries {
    grant_generation: u64,
    by_id: BTreeMap<OperationId, Arc<Entry>>,
    order: VecDeque<OperationId>,
    /// Closed Sessions' terminals whose cleanup has not completed. No handle
    /// reaches them any more, but each keeps its resource permit, so a
    /// descendant whose exit is unconfirmed can never return global capacity.
    /// Bounded by the permits themselves; pruned once cleanup completes.
    quarantine: Vec<Arc<Entry>>,
}

impl Entries {
    fn prune_quarantine(&mut self) {
        self.quarantine.retain(|entry| !entry.evictable());
    }

    fn admit(
        &mut self,
        capacity: &Arc<Semaphore>,
        session: &SessionId,
    ) -> Result<OwnedSemaphorePermit, TerminalAccessError> {
        let permit = match Arc::clone(capacity).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(TryAcquireError::NoPermits) => None,
            Err(TryAcquireError::Closed) => return Err(TerminalAccessError::CapacityUnavailable),
        };
        let session_full = self
            .by_id
            .values()
            .filter(|entry| &entry.session == session)
            .count()
            >= SESSION_RESOURCES;
        if !session_full && self.by_id.len() + self.quarantine.len() < GLOBAL_RESOURCES {
            return permit.ok_or(TerminalAccessError::CapacityUnavailable);
        }

        // At capacity, an exclusively held finished entry can transfer its
        // permit. A worker still holding it must leave the history intact.
        let victim = self
            .order
            .iter()
            .find(|id| {
                self.by_id.get(*id).is_some_and(|entry| {
                    (!session_full || &entry.session == session)
                        && entry.evictable()
                        && (permit.is_some() || Arc::strong_count(entry) == 1)
                })
            })
            .cloned()
            .ok_or(TerminalAccessError::ResourceLimit)?;
        let retired = self
            .by_id
            .remove(&victim)
            .ok_or(TerminalAccessError::CapacityUnavailable)?;
        let permit = match permit {
            Some(permit) => permit,
            None => match Arc::try_unwrap(retired) {
                Ok(entry) => entry.resource,
                Err(retired) => {
                    self.by_id.insert(victim, retired);
                    return Err(TerminalAccessError::CapacityUnavailable);
                }
            },
        };
        self.order.retain(|id| id != &victim);
        Ok(permit)
    }
}

pub(crate) struct TerminalRegistry {
    entries: Mutex<Entries>,
    capacity: Arc<Semaphore>,
    history: Option<Arc<observed::History>>,
    shells: Arc<ShellOwners>,
    /// When this service began, if it keeps history: a command left running
    /// by a call before that is not followed here.
    began_ms: Option<i64>,
    pub(super) language_servers: super::diagnostics::Pool,
    #[cfg(not(windows))]
    told: Arc<crate::process_control::disclosure::ToldSessions>,
}

impl std::fmt::Debug for TerminalRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalRegistry")
            .field("resources", &lock(&self.entries).by_id.len())
            .finish()
    }
}

impl Default for TerminalRegistry {
    fn default() -> Self {
        Self {
            entries: Mutex::new(Entries::default()),
            capacity: Arc::new(Semaphore::new(GLOBAL_RESOURCES)),
            history: None,
            shells: Arc::new(ShellOwners::default()),
            began_ms: None,
            language_servers: super::diagnostics::Pool::default(),
            #[cfg(not(windows))]
            told: Arc::default(),
        }
    }
}

/// Whether an owner has settled the terminal's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Supervision {
    /// Neither the supervisor nor a spawn failure has settled it yet.
    Pending,
    /// The outcome is settled; the command may have run.
    Settled,
    /// Spawn failed with certainty that the command never ran.
    NotStarted,
}

impl Supervision {
    fn is_settled(self) -> bool {
        self != Self::Pending
    }

    /// The supervisor settled the outcome. A start already known to have
    /// failed stays `NotStarted`.
    fn settle(&mut self) {
        if *self == Self::Pending {
            *self = Self::Settled;
        }
    }
}

/// Whether the terminal's end is in durable history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndRecord {
    /// History is configured and the end is not saved yet.
    Pending,
    /// The end was saved to history.
    Recorded,
    /// No history is configured or the Session was erased: nothing to save.
    NotRequired,
}

impl EndRecord {
    fn is_settled(self) -> bool {
        self != Self::Pending
    }
}

struct Observation {
    enforcement: RealizedEnforcement,
    output: output::OutputBuffer,
    cursor: u64,
    exit: Option<ShellTerminal>,
    readers: usize,
    writer_open: bool,
    pipe: PipeState,
    cleanup: CleanupState,
    cleanup_error: Option<Arc<CleanupFailure>>,
    /// A Ctrl-C written to the terminal did not end the command, and the
    /// fallback requested termination. What happened is read from `exit`.
    forced_interrupt: bool,
    end_record: EndRecord,
    /// The blocking spawn owner has returned and cannot install more workers.
    startup_settled: bool,
    supervision: Supervision,
    persistence_error: Option<Arc<CleanupFailure>>,
    process_notes: Vec<String>,
}

impl Observation {
    fn cleanup(&self) -> CleanupState {
        if self.cleanup == CleanupState::Complete && self.readers == 0 && !self.writer_open {
            CleanupState::Complete
        } else {
            CleanupState::Pending
        }
    }

    /// The process is confirmed gone, no startup can add another, and its end
    /// is saved or has failed to be: a failed save must not hold the Session.
    /// Output held open by a process that escaped the command does not count.
    fn is_over(&self) -> bool {
        self.exit.is_some()
            && self.startup_settled
            && self.supervision.is_settled()
            && self.cleanup == CleanupState::Complete
            && (self.end_record.is_settled() || self.persistence_error.is_some())
    }

    fn observed_cleanup_error(&self) -> Option<Arc<CleanupFailure>> {
        let error = match (&self.cleanup_error, &self.persistence_error) {
            (Some(cleanup), Some(persistence)) => Some(Arc::new(CleanupFailure::AndPersistence {
                cleanup: Arc::clone(cleanup),
                persistence: Arc::clone(persistence),
            })),
            (Some(error), None) | (None, Some(error)) => Some(error.clone()),
            (None, None) => None,
        };
        error.or_else(|| {
            (self.exit.is_some()
                && self.pipe == PipeState::TimedOut
                && (self.readers != 0 || self.writer_open))
                .then(|| {
                    Arc::new(CleanupFailure::IoIncomplete {
                        readers: self.readers,
                        writers: usize::from(self.writer_open),
                    })
                })
        })
    }
}

struct Input {
    bytes: Vec<u8>,
    reply: oneshot::Sender<Result<(), InputWriteError>>,
}

struct Entry {
    operation: OperationId,
    session: SessionId,
    spec: ExecSpec,
    write_resources: Vec<PathBuf>,
    observation: Mutex<Observation>,
    control: Mutex<Option<Arc<Mutex<process::Control>>>>,
    input: Mutex<Option<mpsc::Sender<Input>>>,
    /// Input delivered since the last finished line, so a command typed in
    /// pieces is decided whole; `None` once that input is unknown.
    pending_input: Mutex<Option<String>>,
    cancelled: AtomicBool,
    interaction: AtomicBool,
    changed: Notify,
    cancel: Notify,
    resource: OwnedSemaphorePermit,
    history: Option<Arc<observed::History>>,
    ending: Semaphore,
}

/// The longest unfinished input line kept for permission decisions.
const MAX_PENDING_INPUT: usize = 64 * 1024;

impl Entry {
    /// The permission resource lines that join `chars` to the unfinished
    /// line delivered before it, and the line `chars` leaves once delivered.
    /// Nothing is recorded here: a write can be refused or fail after this.
    fn input_line(&self, chars: &str) -> (String, InputLine) {
        let before = lock(&self.pending_input).clone();
        let Some(earlier) = before.clone() else {
            let section = format!("\n{}", grapt_permission::command_safety::UNREAD_INPUT);
            return (
                section,
                InputLine {
                    before,
                    after: None,
                },
            );
        };
        let joined = earlier + chars;
        // An editor ignores Ctrl-C and Ctrl-D in some states, so the line
        // is also read as if they were not typed.
        let line = joined.replace(['\u{3}', '\u{4}'], "");
        let section = if line == chars {
            String::new()
        } else {
            format!("\nstdin line: {line}")
        };
        let tail = grapt_permission::command_safety::unfinished_line(&joined);
        let after = (tail.len() <= MAX_PENDING_INPUT).then(|| tail.to_owned());
        (section, InputLine { before, after })
    }

    /// Record a write's outcome: a delivered decided write leaves its line;
    /// undecided or uncertain input leaves the line unknown.
    fn record_input(&self, line: Option<&InputLine>, delivered: bool) {
        *lock(&self.pending_input) = line
            .filter(|_| delivered)
            .and_then(|line| line.after.clone());
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        lock(&self.input).take();
        // The supervisor owns signalling and reaping, including platform waits.
        self.cancel.notify_one();
    }

    fn evictable(&self) -> bool {
        let data = lock(&self.observation);
        data.exit.is_some()
            && data.startup_settled
            && data.end_record.is_settled()
            && data.pipe.is_settled()
            && data.cleanup() == CleanupState::Complete
            && data.observed_cleanup_error().is_none()
            && !self.interaction.load(Ordering::Acquire)
    }
}

impl TerminalRegistry {
    pub(crate) async fn shutdown_language_servers(
        &self,
    ) -> Result<(), super::diagnostics::ShutdownError> {
        self.language_servers.shutdown().await
    }

    pub(crate) fn with_history(
        gateway: InboxGateway,
        ids: Arc<OsRandomIds>,
        clock: Arc<SystemClock>,
    ) -> Self {
        Self {
            entries: Mutex::new(Entries::default()),
            capacity: Arc::new(Semaphore::new(GLOBAL_RESOURCES)),
            began_ms: Some(clock.now().as_millis()),
            history: Some(Arc::new(observed::History::new(gateway, ids, clock))),
            shells: Arc::new(ShellOwners::default()),
            language_servers: super::diagnostics::Pool::default(),
            #[cfg(not(windows))]
            told: Arc::default(),
        }
    }

    /// `session` as the reader of a command's output.
    #[cfg(not(windows))]
    pub(super) fn reader(&self, session: &SessionId) -> crate::process_control::disclosure::Reader {
        crate::process_control::disclosure::Reader::new(&self.told, session)
    }

    pub(crate) fn began_ms(&self) -> Option<i64> {
        self.began_ms
    }

    pub(crate) fn contains(&self, session: &SessionId, operation: &OperationId) -> bool {
        lock(&self.entries)
            .by_id
            .get(operation)
            .is_some_and(|entry| &entry.session == session)
    }

    /// Whether a command the model started for `session` may still be making
    /// progress: a one-shot shell command, or a terminal, closed or not, with
    /// no outcome yet. An outcome is no proof that the process is gone: one
    /// that could not be confirmed stopped has an outcome too. See
    /// [`Self::commands_over`] for that proof.
    pub(crate) fn command_running(&self, session: &SessionId) -> bool {
        if self.shells.command_running(session) {
            return true;
        }
        let entries = lock(&self.entries);
        entries
            .by_id
            .values()
            .chain(&entries.quarantine)
            .any(|entry| &entry.session == session && lock(&entry.observation).exit.is_none())
    }

    /// Whether every command of `session` is over for good, so that erasing
    /// the Session races neither its processes nor their last record.
    pub(crate) fn commands_over(&self, session: &SessionId) -> bool {
        let entries = lock(&self.entries);
        !self.shells.command_running(session)
            && entries
                .by_id
                .values()
                .chain(&entries.quarantine)
                .filter(|entry| &entry.session == session)
                .all(|entry| lock(&entry.observation).is_over())
    }

    /// Signal only this session's processes, retaining handles and permissions.
    pub(crate) fn cancel_session(&self, session: &SessionId) {
        self.shells.cancel_session(session);
        let entries = lock(&self.entries);
        for entry in entries.by_id.values().chain(&entries.quarantine) {
            if &entry.session == session {
                entry.cancel();
            }
        }
    }

    pub(crate) fn close_session(&self, session: &SessionId) {
        self.shells.cancel_session(session);
        #[cfg(not(windows))]
        self.told.forget(session);
        let mut entries = lock(&self.entries);
        entries.grant_generation = entries.grant_generation.saturating_add(1);
        let mut closed = Vec::new();
        entries.by_id.retain(|_, entry| {
            if &entry.session == session {
                entry.cancel();
                closed.push(Arc::clone(entry));
                false
            } else {
                true
            }
        });
        let retained: std::collections::BTreeSet<_> = entries.by_id.keys().cloned().collect();
        entries.order.retain(|id| retained.contains(id));
        entries.quarantine.extend(closed);
        entries.prune_quarantine();
    }

    /// Fence new execution and drain its execution owner before calling.
    /// This confirms cleanup without removing handles or changing grants.
    pub(crate) async fn stop_session(&self, session: &SessionId) -> Result<(), TerminalStopError> {
        let (terminals, shells) = tokio::join!(
            session_stop::stop_session(self, session),
            self.shells.stop(session),
        );
        match (terminals, shells) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(terminals), Ok(())) => Err(TerminalStopError::Terminal(Box::new(terminals))),
            (Ok(()), Err(shells)) => Err(TerminalStopError::Shell(shells)),
            (Err(terminals), Err(shells)) => Err(TerminalStopError::Both {
                terminals: Box::new(terminals),
                shells,
            }),
        }
    }

    fn reserve(
        &self,
        session: SessionId,
        operation: OperationId,
        mut spec: ExecSpec,
    ) -> Result<Arc<Entry>, TerminalAccessError> {
        let mut entries = lock(&self.entries);
        grants::validate(&entries, &spec)?;
        entries.prune_quarantine();
        if entries.by_id.contains_key(&operation) {
            return Err(TerminalAccessError::DuplicateIdentity);
        }
        let permit = entries.admit(&self.capacity, &session)?;
        let write_resources = spec.environment.release_write_targets();
        let entry = Arc::new(Entry {
            operation: operation.clone(),
            session,
            spec,
            write_resources,
            observation: Mutex::new(Observation {
                enforcement: RealizedEnforcement::HarnessOnly,
                output: output::OutputBuffer::default(),
                cursor: 0,
                exit: None,
                readers: 0,
                writer_open: false,
                pipe: PipeState::Open,
                cleanup: CleanupState::Pending,
                cleanup_error: None,
                forced_interrupt: false,
                end_record: if self.history.is_none() {
                    EndRecord::NotRequired
                } else {
                    EndRecord::Pending
                },
                startup_settled: false,
                supervision: Supervision::Pending,
                persistence_error: None,
                process_notes: Vec::new(),
            }),
            control: Mutex::new(None),
            input: Mutex::new(None),
            pending_input: Mutex::new(Some(String::new())),
            cancelled: AtomicBool::new(false),
            interaction: AtomicBool::new(false),
            changed: Notify::new(),
            cancel: Notify::new(),
            resource: permit,
            history: self.history.clone(),
            ending: Semaphore::new(1),
        });
        entries.order.push_back(operation.clone());
        entries.by_id.insert(operation, Arc::clone(&entry));
        Ok(entry)
    }

    fn live_entry(&self, session: &SessionId, operation: &OperationId) -> Option<Arc<Entry>> {
        lock(&self.entries)
            .by_id
            .get(operation)
            .filter(|entry| &entry.session == session)
            .cloned()
    }

    async fn lookup(
        &self,
        session: &SessionId,
        operation: &OperationId,
    ) -> Result<Arc<Entry>, TerminalAccessError> {
        if let Some(entry) = self.live_entry(session, operation) {
            return Ok(entry);
        }
        if let Some(history) = &self.history {
            if let Some(reason) = history.missing(session, operation).await? {
                return Err(TerminalAccessError::PreviouslyObserved(reason));
            }
        }
        Err(TerminalAccessError::UnknownHandle)
    }
}

impl Drop for TerminalRegistry {
    fn drop(&mut self) {
        for entry in lock(&self.entries).by_id.values() {
            entry.cancel();
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum TerminalAccessError {
    #[error("terminal resources are still draining; capacity is unavailable")]
    CapacityUnavailable,
    #[error("terminal resource limit reached; finish or stop an existing process")]
    ResourceLimit,
    #[error("terminal is busy with another interaction")]
    Busy,
    #[error("duplicate terminal identity")]
    DuplicateIdentity,
    #[error("terminal session_id is absent, expired, or belongs to another Session; status unknown; use history({{}}) to find this session's retained results; do not rerun the command to recover its output")]
    UnknownHandle,
    #[error("{0}")]
    PreviouslyObserved(String),
    #[error("{0}")]
    History(#[from] observed::HistoryError),
    #[error("{0}")]
    Grant(#[from] grants::WriteGrantError),
    #[error("{0}")]
    Input(#[from] arguments::TerminalInputError),
}

#[derive(Debug, thiserror::Error)]
enum InputWriteError {
    #[error("terminal was cancelled")]
    Cancelled,
    #[error("terminal input write failed: {0}")]
    Write(#[source] std::io::Error),
}

#[derive(Debug, thiserror::Error)]
enum CleanupFailure {
    #[error("{0}")]
    Control(#[source] process::ControlError),
    #[error("{0}")]
    Observed(#[source] process::ProcessCleanup),
    #[error("{0}")]
    Poll(#[source] supervise::ObservationError),
    #[error("terminal cancellation task failed: {0}")]
    CancelTask(#[source] tokio::task::JoinError),
    #[cfg(target_os = "linux")]
    #[error("terminal sandbox stop task failed: {0}")]
    SandboxStopTask(#[source] tokio::task::JoinError),
    #[error("terminal cleanup did not confirm process exit within {} ms", STOP_SETTLE_BOUND.as_millis())]
    ReapTimeout(#[source] tokio::time::error::Elapsed),
    #[error("terminal I/O cleanup is incomplete: {readers} output readers and {writers} input writer remain; their resource capacity stays reserved")]
    IoIncomplete { readers: usize, writers: usize },
    #[error("spawn failed without returned process handles; cleanup cannot be confirmed")]
    SpawnWithoutHandles,
    #[error("terminal output read failed: {0}")]
    OutputRead(#[source] std::io::Error),
    #[error("{0}")]
    OutputAppend(&'static str),
    #[error("terminal end could not be saved; its settlement owner is closed")]
    PersistenceOwnerClosed(#[source] tokio::sync::AcquireError),
    #[error("terminal end could not be saved; its handle is retained: {0}")]
    Persistence(#[source] observed::HistoryError),
    #[error("{cleanup}; {persistence}")]
    AndPersistence {
        #[source]
        cleanup: Arc<CleanupFailure>,
        persistence: Arc<CleanupFailure>,
    },
    #[cfg(test)]
    #[error("{0}")]
    TestFixture(&'static str),
}
