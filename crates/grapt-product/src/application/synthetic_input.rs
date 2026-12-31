//! A synthetic input for a Session, how it is admitted, why one is refused,
//! and the receivers its scheduled execution settles. Data only: admitting
//! and scheduling it is `prompt_submission`'s.
use grapt_api::wire::SessionLookupApplicationError;
use grapt_session::inbox::InboxError;
use grapt_types::{DeliveryMode, MessageId, SessionId};
use serde_json::Value;

/// Settles once a scheduled execution has started, or failed to.
pub(crate) type Started =
    tokio::sync::oneshot::Receiver<Result<Option<String>, crate::execution_started::StartRefusal>>;

/// The execution scheduled for a synthetic input.
pub(crate) struct Scheduled {
    pub(crate) started: Started,
    /// Closes once that execution's own task has finished or was dropped,
    /// whatever it did; never waits on another execution.
    pub(crate) ended: tokio::sync::oneshot::Receiver<()>,
}

/// One synthetic input for a Session.
pub(crate) struct Synthetic {
    pub(crate) session: SessionId,
    pub(crate) input: MessageId,
    pub(crate) text: String,
    pub(crate) description: Option<String>,
    pub(crate) metadata: Option<Value>,
    pub(crate) delivery: DeliveryMode,
    pub(crate) resume: bool,
    pub(crate) admission: SyntheticAdmission,
}

/// How a synthetic input is admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SyntheticAdmission {
    Ordinary,
    /// A StateEngine seat's mail wake, marked by [`grapt_session::inbox::SEAT_MAIL_WAKE`]:
    /// a stop holding the Session refuses it, a mail wake still pending there
    /// is driven in its place, and one already taken is not driven again.
    SeatMail,
    /// The one wake a settled child's result gives its idle parent: a stop
    /// holding the Session refuses it, and so does a result already delivered.
    AgentResult(grapt_types::SubagentOperationId),
    /// The one wake the named record of a finished background command gives its
    /// idle Session, refused as an agent result's is.
    ShellResult(MessageId),
    /// The one wake the user's answer to this question gives its idle Session,
    /// refused as an agent result's is.
    Answer(grapt_types::FormId),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SyntheticSubmitError {
    #[error("{0}")]
    Admission(#[from] SyntheticRefusal),
    #[error("execution owner closed before accepting custody")]
    Custody(#[source] tokio::sync::oneshot::error::RecvError),
    #[error("{0}")]
    Start(#[from] crate::execution_started::StartRefusal),
}

/// Why a synthetic input was not admitted or scheduled.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SyntheticRefusal {
    /// The Session cannot take this input: it is absent, or refuses it.
    #[error("{0}")]
    Session(String),
    /// A stop holds the Session; only its user restarts it.
    #[error("{}", InboxError::NativeWakeHeld)]
    Held,
    /// The result it wakes for was delivered, or woken for, already.
    #[error("the result no longer needs a wake")]
    Delivered,
    /// Capacity, storage or the writer is unavailable for now; a retry can
    /// succeed.
    #[error("{0}")]
    Unavailable(String),
}

impl SyntheticRefusal {
    pub(crate) fn lookup(error: SessionLookupApplicationError) -> Self {
        match error {
            SessionLookupApplicationError::Unavailable => {
                Self::Unavailable("the Session store is unavailable".into())
            }
            refused => Self::Session(format!("{refused:?}")),
        }
    }

    pub(crate) fn inbox(error: InboxError) -> Self {
        match error {
            InboxError::NativeWakeHeld => Self::Held,
            InboxError::ReservedInput { .. }
            | InboxError::Conflict { .. }
            | InboxError::Corruption { .. }
            | InboxError::PendingBound(_) => Self::Session(error.to_string()),
            unavailable => Self::Unavailable(unavailable.to_string()),
        }
    }
}
