use std::fmt::Write;

use tokio::sync::watch;

use super::DRAIN_BOUND;

#[derive(Debug, thiserror::Error)]
pub enum WakeError {
    #[error("{0}")]
    WorkspaceRoot(#[source] std::io::Error),
    #[cfg(windows)]
    #[error("workspace is not UTF-8")]
    WorkspaceEncoding,
    #[error("Session stop could not confirm execution-owner completion within {} seconds", DRAIN_BOUND.as_secs())]
    DrainTimeout(#[source] tokio::time::error::Elapsed),
    #[error("Session execution-owner completion is unavailable")]
    DrainUnavailable(#[source] tokio::sync::AcquireError),
    #[error("the Session wake capacity is unavailable")]
    SessionCapacity,
    #[error("the active execution identity changed")]
    ExecutionChanged,
    #[error("Session stop is in progress; retry the prompt after it completes")]
    PromptDuringStop,
    #[error("the Session is busy with a rewind or reconcile; retry the prompt after it completes")]
    ExclusiveSession,
    #[error("Session waiter custody is unavailable")]
    WaiterCapacity,
    #[error("workspace wake owner is unavailable")]
    WorkspaceOwnerUnavailable,
    #[error("this workspace or a nested workspace has admitted work or file undo in progress")]
    OverlappingWorkspace,
    #[error("workspace wake capacity is unavailable")]
    WorkspaceCapacity,
    #[error("workspace wake capacity is unavailable")]
    WorkspacePermit(#[source] tokio::sync::TryAcquireError),
    #[error("wake custody belongs to a different Session")]
    WrongSession,
    #[error("Session activity was cancelled")]
    ActivityCancelled,
    #[error("this Session already has four running wake owners")]
    RunningCapacity(#[source] tokio::sync::TryAcquireError),
    #[error(
        "Restart cancelled before execution custody was acquired; the message remains queued."
    )]
    RestartCancelled,
    #[error("Interrupted execution has not released custody; the message remains queued.")]
    RestartTimeout(#[source] tokio::time::error::Elapsed),
}

#[derive(Debug, thiserror::Error)]
pub enum IdleReservationError {
    #[error("the Session wake capacity is unavailable")]
    ServiceCapacity,
    #[error("Session stop is in progress; wait for its completion")]
    Stopping,
    #[error("the Session has an admitted wake; wait for it before rewinding")]
    AdmittedWork,
    #[error("the Session has an admitted wake; wait for it before rewinding")]
    Permits(#[source] tokio::sync::TryAcquireError),
}

impl From<WakeError> for String {
    fn from(error: WakeError) -> Self {
        error.to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StopAdmissionError<E> {
    #[error("{0}")]
    Custody(#[from] WakeError),
    #[error("{0}")]
    Interrupt(#[source] E),
}

#[derive(Debug, thiserror::Error)]
pub enum StopReceiptError {
    #[error("Session stop owner ended without a completion receipt; retry stop")]
    Dropped,
    #[error("Session stop owner ended without a completion receipt; retry stop")]
    Closed(#[source] watch::error::RecvError),
    #[error("Session stop incomplete: {0}. Retry stop to confirm cleanup before relaunching.")]
    Incomplete(#[source] StopIncomplete),
    #[error("{0}")]
    ResumePending(String),
    #[error("{0}")]
    PendingRead(#[source] grapt_session::inbox::InboxError),
}

#[derive(Debug, thiserror::Error)]
pub enum StopFailure {
    #[error("{0}")]
    Custody(#[from] WakeError),
    #[error("native wake hold could not be saved: {0}")]
    Hold(#[source] WakeHoldError),
    #[error("Session execution is still listed as running")]
    ExecutionStillRunning,
    #[error("{0}")]
    Processes(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("open questions could not be withdrawn: {0}")]
    Questions(#[source] Box<dyn std::error::Error + Send + Sync>),
}

#[derive(Debug, thiserror::Error)]
pub enum WakeHoldError {
    #[error("{0}")]
    Writer(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    Gateway(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Persist(#[source] grapt_session::inbox::InboxError),
}

#[derive(Debug, thiserror::Error)]
#[error("{first}{}", additional_stop_failures(.rest))]
pub struct StopIncomplete {
    #[source]
    first: StopFailure,
    rest: Vec<StopFailure>,
}

impl StopIncomplete {
    pub fn from_failures(failures: Vec<StopFailure>) -> Option<Self> {
        let mut failures = failures.into_iter();
        Some(Self {
            first: failures.next()?,
            rest: failures.collect(),
        })
    }
}

fn additional_stop_failures(rest: &[StopFailure]) -> String {
    let mut text = String::new();
    for failure in rest {
        let _ = write!(text, "; {failure}");
    }
    text
}
