//! Shared execution vocabulary for provider requests and their consumers.

pub(crate) const ATTEMPT_RECEIPT_BYTES: u32 = 2_048;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ExecutionRefusal {
    #[error("live provider composition refused: {0}")]
    Compose(String),
    #[error("live provider composition refused: {0}")]
    ComposeSource(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("live provider execution refused: {0}")]
    Run(String),
    #[error("live provider execution refused: {0}")]
    RunSource(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("live provider execution refused: {0}")]
    PublishedFailure(#[source] grapt_runtime::CoordinatorError),
}

impl ExecutionRefusal {
    pub(crate) fn compose_source(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::ComposeSource(Box::new(error))
    }

    pub(crate) fn run_source(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::RunSource(Box::new(error))
    }

    pub(crate) fn settled_run(error: grapt_runtime::CoordinatorError, published: bool) -> Self {
        if published {
            Self::PublishedFailure(error)
        } else {
            Self::run_source(error)
        }
    }

    /// The product-authored reason, without the refusal's own label.
    pub(crate) fn reason(self) -> String {
        match self {
            Self::Compose(reason) | Self::Run(reason) => reason,
            Self::PublishedFailure(error) => error.to_string(),
            Self::ComposeSource(error) | Self::RunSource(error) => error.to_string(),
        }
    }
}

pub(crate) enum TransientContext {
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
    /// The time limit the starter gave this execution, such as a helper's budget.
    TimeLimit,
}
impl StopReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ServeWindowExpired => "serve-window-expired",
            Self::ServiceStopped => "service-stopped",
            Self::TerminalClosed => "terminal-closed",
            Self::TimeLimit => "time-limit",
        }
    }
    pub(crate) fn durable(self) -> grapt_session::execution::InterruptionReason {
        match self {
            Self::ServeWindowExpired => {
                grapt_session::execution::InterruptionReason::ServeWindowExpired
            }
            Self::ServiceStopped | Self::TerminalClosed => {
                grapt_session::execution::InterruptionReason::Shutdown
            }
            Self::TimeLimit => grapt_session::execution::InterruptionReason::TimeLimit,
        }
    }
    /// Why a service stop should let the turn continue later, or none when the
    /// stop was the user's own decision.
    ///
    /// A service restart is not a statement about the work, so its turn stays
    /// continuable. A terminal close is the user closing the session (F23), and
    /// it stays closed; it is never recorded as resumable. A time limit was
    /// answered to whoever set it, so nothing continues it either.
    pub(crate) fn resume_cause(self) -> Option<grapt_session::interrupted_turn::StoppedBy> {
        match self {
            Self::ServiceStopped => {
                Some(grapt_session::interrupted_turn::StoppedBy::ServiceShutdown)
            }
            Self::ServeWindowExpired => {
                Some(grapt_session::interrupted_turn::StoppedBy::ServeWindowExpired)
            }
            Self::TerminalClosed | Self::TimeLimit => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SpawnCloseError {
    #[error("{0}")]
    Join(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Settlement(#[source] SpawnSettlementError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SpawnSettlementError {
    #[error("spawn ended without returning custody to its owner")]
    LostCustody(#[source] tokio::sync::oneshot::error::RecvError),
    #[error("unused child worktree {} was not removed: {source}", .checkout.display())]
    RemoveWorktree {
        checkout: std::path::PathBuf,
        #[source]
        source: grapt_worktree::WorktreeError,
    },
    #[error("spawned child {0} disappeared before settlement")]
    ChildDisappeared(grapt_types::SubagentOperationId),
    #[error("could not settle spawned child {operation}: {source}")]
    ChildSettlement {
        operation: grapt_types::SubagentOperationId,
        #[source]
        source: SpawnSettlementWriteError,
    },
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SpawnSettlementWriteError {
    #[error("{0}")]
    Gateway(#[source] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Store(#[source] grapt_session::subagent::service::SubagentError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TerminalStopError {
    #[error("{0}")]
    Terminal(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    Shell(#[source] crate::process_control::ShellStopError),
    #[error("{terminals}; {shells}")]
    Both {
        terminals: Box<dyn std::error::Error + Send + Sync>,
        #[source]
        shells: crate::process_control::ShellStopError,
    },
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProcessStopError {
    #[error("{0}")]
    Terminal(#[source] TerminalStopError),
    #[error("{0}")]
    Workers(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{terminals}; {workers}")]
    Both {
        #[source]
        terminals: TerminalStopError,
        workers: Box<dyn std::error::Error + Send + Sync>,
    },
}

/// A single registry observation; never retained as a second activity map.
#[derive(Clone)]
pub(crate) struct StatusInputs {
    pub execution: grapt_types::ExecutionId,
    pub retry: Option<grapt_api::wire::SessionStatusInfo>,
    pub phase: Option<grapt_api::wire::SessionStatusPhase>,
    pub available: bool,
    pub human_input: Option<crate::human_input::Kind>,
    pub preparing: bool,
    pub cancelled: bool,
    pub shutdown: Option<StopReason>,
}

#[derive(Debug)]
pub(crate) struct RunningWriteGrant {
    pub operation: grapt_types::OperationId,
    pub resource: String,
}

/// Why a typed command did not run, or ran without a readable result.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UserShellError {
    /// Preparing the run, or reading or rendering its result, failed.
    #[error("{0}")]
    Failed(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("shell call identity is invalid")]
    CallId,
    /// Permission, plan mode, the sandbox or the effect refused; nothing ran.
    #[error("{detail}")]
    Refused {
        reason: grapt_types::ToolFailureReason,
        detail: String,
    },
    #[error("shell command result is missing")]
    Missing,
}

/// What one typed command is: who runs it, where, and its stop signal.
pub(crate) struct UserShell {
    pub session: grapt_types::SessionId,
    pub message: grapt_types::MessageId,
    pub agent: grapt_types::AgentId,
    pub principal: grapt_api::SealedPrincipal,
    pub command: String,
    /// Fired to stop the command; its process group is reaped before the
    /// run returns.
    pub cancellation: grapt_runtime::ToolCancellation,
}
