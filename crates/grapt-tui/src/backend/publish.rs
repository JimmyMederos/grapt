//! The hand-off between the protocol thread and the UI. Neither side waits on
//! the other: the backend builds a view only into an empty slot, and the UI
//! takes whatever is there.
//!
//! The newest view wins without any merge. The transcript lives in client
//! state and its row diff is taken against what the UI last consumed, so a view
//! the backend skips while the slot is full loses nothing: the next view it
//! builds carries every change since the one the UI took.
use super::failure::OccupiedHandoff;
use super::{Failure, Update};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    mpsc::SyncSender,
    Arc, Mutex, PoisonError,
};
use std::time::Duration;
use tokio::time::Instant;

/// How long one backend pass may run before the footer reports lag.
pub const LAG_AFTER: Duration = Duration::from_secs(1);

/// The most quit requests waiting at once: the UI's own, a console close and
/// a panic close.
const QUITS: usize = 4;

/// The acknowledgement a quit request waits on.
pub type QuitReply = SyncSender<Result<(), QuitError>>;

/// Why a quit did not confirm its session stop.
#[derive(Debug, thiserror::Error)]
pub enum QuitError {
    #[error("{0}")]
    Stop(#[source] super::StopError),
    #[error("Earlier stop was not confirmed; retry quit after status recovers: {0}")]
    EarlierStop(#[source] super::StopError),
    #[error("Import is still running; wait for its result before closing.")]
    ImportRunning,
    #[error("Exited before the session stop was confirmed")]
    Unconfirmed,
    #[error("Stopping session timed out; terminal kept open")]
    TimedOut,
    #[error("Session stop was not confirmed; terminal kept open")]
    ReplyLost,
}

/// Commands waiting at the backend above this depth are shown with the lag.
pub const SHOWN_DEPTH: usize = 8;

pub use crate::ids::{CommandId, Link};

#[derive(Clone)]
pub struct Handoff {
    slot: Arc<Mutex<Slot>>,
    liveness: Arc<Liveness>,
}

#[derive(Default)]
struct Slot {
    update: Option<Update>,
    failure: Option<Failure>,
}

/// The backend loop's own liveness: when the pass now running began, and how
/// many commands the UI has handed it that it has not yet received.
struct Liveness {
    base: Instant,
    /// Milliseconds after `base` plus one; zero while the loop waits.
    pass_began: AtomicU64,
    intake: AtomicUsize,
    stopped: AtomicBool,
    /// A model refresh the UI asked for on its own: requests coalesce here
    /// instead of queueing behind a stuck backend.
    refresh: AtomicBool,
    /// Quit requests, read apart from the command intake so none waits
    /// behind it.
    quits: Mutex<Vec<QuitReply>>,
    next_command: AtomicU64,
}

impl Default for Handoff {
    fn default() -> Self {
        Self {
            slot: Arc::default(),
            liveness: Arc::new(Liveness {
                base: Instant::now(),
                pass_began: AtomicU64::new(0),
                intake: AtomicUsize::new(0),
                stopped: AtomicBool::new(false),
                refresh: AtomicBool::new(false),
                quits: Mutex::default(),
                next_command: AtomicU64::new(1),
            }),
        }
    }
}

impl Handoff {
    /// The terminal has already ended. Unlike a quit request this cannot
    /// be refused or queued behind a command.
    pub(super) fn stop(&self) {
        self.liveness.stopped.store(true, Ordering::Release);
    }

    pub(super) fn stopped(&self) -> bool {
        self.liveness.stopped.load(Ordering::Acquire)
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the UI took the last view. Only the backend fills the slot, so
    /// a vacant slot stays vacant until the backend's next `put`.
    pub fn vacant(&self) -> bool {
        self.slot().update.is_none()
    }

    /// Hand over a view built for a vacant slot. An occupied slot refuses it
    /// whole rather than drop either view.
    pub fn put(&self, update: Update) -> Result<(), OccupiedHandoff> {
        let mut slot = self.slot();
        if slot.update.is_some() {
            return Err(OccupiedHandoff);
        }
        slot.update = Some(update);
        Ok(())
    }

    /// The backend ended. Any view still in the slot is delivered first.
    pub fn fail(&self, failure: Failure) {
        self.slot().failure = Some(failure);
    }

    /// The UI's side: the pending view, then a failure once no view is left.
    pub fn take(&self) -> Option<Result<Update, Failure>> {
        let mut slot = self.slot();
        match slot.update.take() {
            Some(update) => Some(Ok(update)),
            None => slot.failure.take().map(Err),
        }
    }

    /// The loop starts a pass.
    pub fn working(&self) {
        let elapsed = self.liveness.base.elapsed().as_millis();
        let stamp = u64::try_from(elapsed).unwrap_or(u64::MAX).saturating_add(1);
        self.liveness.pass_began.store(stamp, Ordering::Release);
    }

    /// The loop waits for work.
    pub fn waiting(&self) {
        self.liveness.pass_began.store(0, Ordering::Release);
    }

    /// How long the running pass has taken, or `None` while the loop waits.
    pub fn pass_age(&self) -> Option<Duration> {
        let began = self
            .liveness
            .pass_began
            .load(Ordering::Acquire)
            .checked_sub(1)?;
        let elapsed = self.liveness.base.elapsed();
        Some(elapsed.saturating_sub(Duration::from_millis(began)))
    }

    /// A command with its newly minted identity, ready for the channel.
    pub fn envelope(&self, command: super::Command) -> (CommandId, super::Command) {
        let id = self.liveness.next_command.fetch_add(1, Ordering::AcqRel);
        (CommandId(id), command)
    }

    /// The next identity to be minted: every command minted so far has a
    /// lower one.
    pub fn minted(&self) -> CommandId {
        CommandId(self.liveness.next_command.load(Ordering::Acquire))
    }

    /// The UI handed the backend a command.
    pub fn handed(&self) {
        self.liveness.intake.fetch_add(1, Ordering::AcqRel);
    }

    /// The backend received one.
    pub fn received(&self) {
        let _ = self
            .liveness
            .intake
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |depth| {
                depth.checked_sub(1)
            });
    }

    /// Ask for a model refresh; repeated asks before the backend sees one
    /// are one refresh.
    pub fn request_refresh(&self) {
        self.liveness.refresh.store(true, Ordering::Release);
    }

    /// The backend's side of the refresh flag, cleared as it is read.
    pub fn refresh_requested(&self) -> bool {
        self.liveness.refresh.swap(false, Ordering::AcqRel)
    }

    /// Ask the backend to quit, ahead of every queued command.
    pub fn request_quit(&self, reply: QuitReply) -> Result<(), super::SendError> {
        let mut quits = self
            .liveness
            .quits
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if quits.len() >= QUITS {
            return Err(super::SendError::QuitWaiting);
        }
        quits.push(reply);
        Ok(())
    }

    /// Whether a quit waits to be read.
    pub fn quit_waiting(&self) -> bool {
        !self
            .liveness
            .quits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    /// The backend's side of the quit requests, emptied as they are read.
    pub fn take_quits(&self) -> Vec<QuitReply> {
        std::mem::take(
            &mut *self
                .liveness
                .quits
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Commands handed over and not yet received.
    pub fn intake(&self) -> usize {
        self.liveness.intake.load(Ordering::Acquire)
    }
}

impl Link {
    pub fn of(
        status: grapt_client::client::ConnectionStatus,
        state: &grapt_client::supervise::Connection,
    ) -> Self {
        use grapt_client::{client::ConnectionStatus, supervise::Connection};
        match (status, state) {
            (ConnectionStatus::Live, _) => Self::Connected,
            (_, Connection::Refused { .. }) => Self::Offline,
            (_, Connection::Replacing { attempt } | Connection::Disconnected { attempt, .. }) => {
                Self::Reconnecting(Some(*attempt))
            }
            (ConnectionStatus::Reconnecting, _) => Self::Reconnecting(None),
            (ConnectionStatus::Offline, _) => Self::Offline,
        }
    }
}

/// The footer's heartbeat: the connection first, then the backend's lag.
pub fn heartbeat(link: Link, pass_age: Option<Duration>, intake: usize) -> String {
    match link {
        Link::Reconnecting(Some(attempt)) => format!("reconnecting {attempt}"),
        Link::Reconnecting(None) => "reconnecting".into(),
        Link::Offline => "offline".into(),
        Link::Connected if pass_age.is_some_and(|age| age >= LAG_AFTER) => {
            if intake > SHOWN_DEPTH {
                format!("lagged · {intake} commands waiting")
            } else {
                "lagged".into()
            }
        }
        Link::Connected => "connected".into(),
    }
}
