//! A synthetic input for a Session, how it is admitted, why one is refused,
//! and the receivers its scheduled execution settles. Data only: admitting
//! and scheduling it is `prompt_submission`'s.
use grapt_api::wire::SessionLookupApplicationError;
use grapt_session::inbox::InboxError;
use grapt_types::{DeliveryMode, MessageId, SessionId};
use serde_json::Value;

/// Settles once a scheduled execution has started, or failed to.
pub(in crate::dogfood) type Started =
    tokio::sync::oneshot::Receiver<Result<Option<String>, String>>;

/// The execution scheduled for a synthetic input.
pub(in crate::dogfood) struct Scheduled {
    pub(in crate::dogfood) started: Started,
    /// Closes once that execution's own task has finished or was dropped,
    /// whatever it did; never waits on another execution.
    pub(in crate::dogfood) ended: tokio::sync::oneshot::Receiver<()>,
}

/// One synthetic input for a Session.
pub(in crate::dogfood) struct Synthetic {
    pub(in crate::dogfood) session: SessionId,
    pub(in crate::dogfood) input: MessageId,
    pub(in crate::dogfood) text: String,
    pub(in crate::dogfood) description: Option<String>,
    pub(in crate::dogfood) metadata: Option<Value>,
    pub(in crate::dogfood) delivery: DeliveryMode,
    pub(in crate::dogfood) resume: bool,
    pub(in crate::dogfood) admission: SyntheticAdmission,
}

/// How a synthetic input is admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::dogfood) enum SyntheticAdmission {
    Ordinary,
    /// A StateEngine seat's mail wake, marked by [`grapt_session::inbox::SEAT_MAIL_WAKE`]:
    /// a stop holding the Session refuses it, a mail wake still pending there
    /// is driven in its place, and one already taken is not driven again.
    SeatMail,
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum SyntheticSubmitError {
    #[error("{0}")]
    Admission(#[from] SyntheticRefusal),
    #[error("execution owner closed before accepting custody")]
    Custody(#[source] tokio::sync::oneshot::error::RecvError),
    #[error("{0}")]
    Start(String),
}

/// Why a synthetic input was not admitted or scheduled.
#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum SyntheticRefusal {
    /// The Session cannot take this input: it is absent, or refuses it.
    #[error("{0}")]
    Session(String),
    /// A stop holds the Session; only its user restarts it.
    #[error("{}", InboxError::NativeWakeHeld)]
    Held,
    /// Capacity, storage or the writer is unavailable for now; a retry can
    /// succeed.
    #[error("{0}")]
    Unavailable(String),
}

impl SyntheticRefusal {
    pub(in crate::dogfood) fn lookup(error: SessionLookupApplicationError) -> Self {
        match error {
            SessionLookupApplicationError::Unavailable => {
                Self::Unavailable("the Session store is unavailable".into())
            }
            refused => Self::Session(format!("{refused:?}")),
        }
    }

    pub(in crate::dogfood) fn inbox(error: InboxError) -> Self {
        match error {
            InboxError::NativeWakeHeld => Self::Held,
            InboxError::Conflict { .. }
            | InboxError::Corruption { .. }
            | InboxError::PendingBound(_) => Self::Session(error.to_string()),
            unavailable => Self::Unavailable(unavailable.to_string()),
        }
    }
}
