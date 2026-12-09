//! Typed receipts and failures emitted by a run.
use grapt_types::{MessageId, ProjectId, SessionId};
use serde::Serialize;
use thiserror::Error;

use crate::failure::ExitClass;
use crate::{AdvisoryError, ApiClientError, ConvergenceError, OutputError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationCause {
    Sigint,
    Sigterm,
    /// A hangup: the terminal or console that owned this run went away. It
    /// takes the same explicit-stop path as SIGINT/SIGTERM, because a hangup is
    /// a deliberate close, not the silent loss the close grace covers.
    Sighup,
    Acp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationOutcome {
    AlreadyTerminal,
    InterruptSettled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunReceipt {
    pub schema: &'static str,
    #[serde(serialize_with = "serialize_session")]
    pub session: SessionId,
    pub prompted: bool,
    pub cancelled: Option<CancellationCause>,
    pub cancellation_outcome: Option<CancellationOutcome>,
    pub exit: ExitClass,
    pub pre_visible_attempts: u32,
}

#[derive(Debug, Error)]
pub enum RunError {
    #[error("API client refused the operation: {0}")]
    Api(#[from] ApiClientError),
    #[error("output refused the operation: {0}")]
    Output(#[from] OutputError),
    #[error("cannot start in the working directory: {0}")]
    WorkingDirectory(String),
    #[error("no session matched the requested project")]
    NoSession,
    #[error(
        "matching sessions have unreadable metadata; select another session or start a new one"
    )]
    SessionMetadataUnavailable,
    #[error("session selection reached its page bound or a page made no progress; select a session explicitly")]
    SessionSelectionIncomplete,
    #[error("could not fork session {session}: {source}")]
    Fork {
        session: SessionId,
        source: ApiClientError,
    },
    #[error(
        "session {session} belongs to project {found}, not {requested}; select a session of the requested project or omit --project"
    )]
    WrongProject {
        session: SessionId,
        requested: ProjectId,
        found: ProjectId,
    },
    #[error("cancellation raced with terminal settlement")]
    CancellationRace,
    #[error("retry bound is zero or exceeds the production maximum")]
    RetryBound,
    #[error("signal stream failed: {0:?}")]
    Signal(std::io::ErrorKind),
    #[error("session published no terminal truth and no live output or durable progress within {maximum} consecutive quiet polls{pending}")]
    TerminalTimeout { maximum: u16, pending: String },
    #[error("advisory event was refused: {0}")]
    Advisory(#[from] AdvisoryError),
    #[error("advisory cursor convergence was refused: {0}")]
    Convergence(#[from] ConvergenceError),
    #[error("the Session's execution failed: {0}")]
    Execution(String),
    #[error("{0}")]
    BudgetExceeded(String),
    #[error("{0}")]
    BudgetUnverifiable(String),
    #[error("the final assistant response did not match --output-schema: {0}")]
    OutputSchema(#[source] grapt_schema::SchemaError),
    #[error("the run produced no completed final assistant response for --output-schema")]
    MissingStructuredOutput,
    /// The prompt was admitted and stays queued; its turn was blocked.
    #[error("{0}")]
    NotRunYet(String),
    #[error("session {session} history never showed this run's admitted prompt {message}")]
    AdmissionUnseen { session: SessionId, message: String },
    #[error("this run's rows exceeded {maximum} history pages before its admitted prompt")]
    AdmissionPageBound { maximum: u16 },
    #[error("SSE reconnected more than {maximum} consecutive times without durable progress or live output")]
    SseReconnectBound { maximum: u8 },
    #[error("observed SSE events exceeded their finite {maximum}-event bound")]
    SseEventBound { maximum: u32 },
}

impl RunError {
    pub(super) fn from_execution(
        failure: crate::render::ExecutionFailure<'_>,
        budget: Option<grapt_types::UsdLimit>,
    ) -> Self {
        let message = match failure {
            crate::render::ExecutionFailure::Assistant(message) => {
                return Self::Execution(message.to_owned())
            }
            crate::render::ExecutionFailure::System(message) => message,
        };
        // The durable system notice displays the public name for a named
        // refusal. Match that name, independently of the diagnostic prose.
        if budget.is_some() {
            match message
                .strip_prefix("Execution failed (")
                .and_then(|named| named.split_once("): "))
            {
                Some((grapt_types::USD_BUDGET_EXCEEDED, detail)) => {
                    return Self::BudgetExceeded(detail.to_owned())
                }
                Some((grapt_types::USD_BUDGET_UNVERIFIABLE, detail)) => {
                    return Self::BudgetUnverifiable(detail.to_owned())
                }
                _ => {}
            }
        }
        Self::Execution(message.to_owned())
    }

    pub(crate) fn budget_outcome(&self) -> Option<serde_json::Value> {
        let (kind, message) = match self {
            Self::BudgetExceeded(message) => ("budget_exceeded", message),
            Self::BudgetUnverifiable(message) => ("budget_unverifiable", message),
            _ => return None,
        };
        Some(serde_json::json!({
            "schema": "grapt.cli.budget-outcome.v1",
            "type": kind,
            "message": message,
        }))
    }

    pub const fn exit_class(&self) -> ExitClass {
        match self {
            Self::Output(_) => ExitClass::Output,
            Self::Api(error) | Self::Fork { source: error, .. } => error.exit_class(),
            Self::NoSession => ExitClass::NotFound,
            Self::WrongProject { .. } => ExitClass::Refused,
            Self::WorkingDirectory(_) | Self::RetryBound => ExitClass::Usage,
            _ => ExitClass::Remote,
        }
    }
}

pub(super) fn serialize_session<S>(session: &SessionId, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.collect_str(session)
}

/// Acceptance of a background prompt, separate from its eventual outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundReceipt {
    pub schema: &'static str,
    #[serde(serialize_with = "serialize_session")]
    pub session: SessionId,
    #[serde(serialize_with = "serialize_message")]
    pub message: MessageId,
    pub queued: Option<String>,
}

fn serialize_message<S: serde::Serializer>(
    message: &MessageId,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(message.as_str())
}
