//! Shared execution vocabulary for provider requests and their consumers.

pub(super) const ATTEMPT_RECEIPT_BYTES: u32 = 2_048;

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum ExecutionRefusal {
    #[error("live provider composition refused: {0}")]
    Compose(String),
    #[error("live provider execution refused: {0}")]
    Run(String),
    #[error("live provider execution refused: {0}")]
    PublishedFailure(String),
}

impl ExecutionRefusal {
    /// The product-authored reason, without the refusal's own label.
    pub(in crate::dogfood) fn reason(self) -> String {
        match self {
            Self::Compose(reason) | Self::Run(reason) | Self::PublishedFailure(reason) => reason,
        }
    }
}

pub(in crate::dogfood) enum TransientContext {
    Plugin {
        history: Vec<grapt_provider::CodexInputItem>,
        hook: Option<serde_json::Value>,
    },
    SideQuestion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopReason {
    ServeWindowExpired,
    ServiceStopped,
    TerminalClosed,
}
impl StopReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ServeWindowExpired => "serve-window-expired",
            Self::ServiceStopped => "service-stopped",
            Self::TerminalClosed => "terminal-closed",
        }
    }
    pub(in crate::dogfood) fn durable(self) -> grapt_session::execution::InterruptionReason {
        match self {
            Self::ServeWindowExpired => {
                grapt_session::execution::InterruptionReason::ServeWindowExpired
            }
            _ => grapt_session::execution::InterruptionReason::Shutdown,
        }
    }
    /// Why a service stop should let the turn continue later, or none when the
    /// stop was the user's own decision.
    ///
    /// A service restart is not a statement about the work, so its turn stays
    /// continuable. A terminal close is the user closing the session (F23), and
    /// it stays closed; it is never recorded as resumable.
    pub(in crate::dogfood) fn resume_cause(
        self,
    ) -> Option<grapt_session::interrupted_turn::StoppedBy> {
        match self {
            Self::ServiceStopped => {
                Some(grapt_session::interrupted_turn::StoppedBy::ServiceShutdown)
            }
            Self::ServeWindowExpired => {
                Some(grapt_session::interrupted_turn::StoppedBy::ServeWindowExpired)
            }
            Self::TerminalClosed => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SpawnCloseError {
    #[error("{0}")]
    Join(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Settlement(String),
}

/// A single registry observation; never retained as a second activity map.
#[derive(Clone)]
pub(in crate::dogfood) struct StatusInputs {
    pub execution: grapt_types::ExecutionId,
    pub retry: Option<grapt_api::u3a::SessionStatusInfo>,
    pub phase: Option<grapt_api::u3a::SessionStatusPhase>,
    pub available: bool,
    pub human_input: Option<super::human_input::Kind>,
    pub preparing: bool,
    pub cancelled: bool,
    pub shutdown: Option<StopReason>,
}

#[derive(Debug)]
pub(in crate::dogfood) struct RunningWriteGrant {
    pub operation: grapt_types::OperationId,
    pub resource: String,
}
