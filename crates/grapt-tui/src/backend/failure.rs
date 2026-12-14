//! Why backend work stops: the protocol loop ending, the view hand-off it
//! found occupied, its wake channel closing, and a session stop the service
//! never confirmed. Every cause stays typed across the thread hand-off.
use grapt_client::ClientError;
use std::sync::{mpsc, Arc};

/// Why the protocol loop ended. The status line renders it; the typed cause
/// travels with it across the thread hand-off.
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    /// Bridge initialization failed before any Session attachment could run.
    #[error("{0}")]
    Unattached(#[source] crate::bridge::OpenError),
    #[error("{0}")]
    Ended(#[source] DriverError),
}

impl Failure {
    /// Whether no Session attachment ever ran, so a local exit is safe.
    pub fn unattached(&self) -> bool {
        matches!(self, Self::Unattached(_))
    }
}

/// Why the protocol loop ended after its bridge opened.
#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    #[error("{0}")]
    Handoff(#[from] OccupiedHandoff),
    #[error("{0}")]
    Wake(#[from] WakeError),
    #[error("{0}")]
    ReadWorker(#[source] std::io::Error),
}

/// The backend built a view while the UI had not taken the last one.
#[derive(Debug, thiserror::Error)]
#[error("the view hand-off was still occupied")]
pub struct OccupiedHandoff;

/// The loop's wake channel closed: nothing can wake the protocol loop again.
#[derive(Debug, thiserror::Error)]
pub enum WakeError {
    #[error("{0}")]
    Closed(#[source] mpsc::RecvError),
    #[error("{0}")]
    ClosedWhileTimed(#[source] mpsc::RecvTimeoutError),
}

/// The service's refusal when a fenced stop's execution is no longer running.
const ENDED: &str = "the active execution identity changed";

/// Why a session stop was not confirmed.
#[derive(Debug, Clone, thiserror::Error)]
pub enum StopError {
    /// The service or its connection refused the stop. Shared, because the
    /// one refusal answers both the stop's own reply and a quit waiting on it.
    #[error("{0}")]
    Refused(#[source] Arc<ClientError>),
    #[error("Session stop worker ended without confirmation; retry stop.")]
    WorkerEnded,
}

impl StopError {
    /// Only a fenced stop can learn that its execution already ended.
    pub(super) fn execution_ended(&self) -> bool {
        match self {
            Self::Refused(error) => error.to_string().contains(ENDED),
            Self::WorkerEnded => false,
        }
    }
}
