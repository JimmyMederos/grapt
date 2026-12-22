//! How a request to the versioned API, or an event stream from it, fails.
use http::StatusCode;
use thiserror::Error;

use crate::http::TransportFailure;

#[derive(Debug, Error)]
pub enum ApiClientError {
    #[error("endpoint is not an admitted absolute root URL")]
    InvalidEndpoint,
    #[error("TLS client construction failed: {0}")]
    Tls(String),
    #[error("HTTP client construction failed: {0}")]
    Build(String),
    #[error("request body encoding failed")]
    Encode,
    #[error("request transport failed before a complete response: {0}")]
    Transport(#[source] TransportFailure),
    /// The service in this process gave no complete answer.
    #[error("the in-process service gave no complete answer: {0}")]
    Local(grapt_api::LocalError),
    #[error(
        "transport to {service} stalled after {failures} consecutive transport failures; last: {last}"
    )]
    TransportStalled {
        failures: u32,
        service: String,
        last: String,
    },
    #[error("the embedded service exited with {status} before answering")]
    EmbeddedServiceExited { status: std::process::ExitStatus },
    #[error("server returned HTTP status {0}")]
    Status(StatusCode),
    #[error("server returned HTTP status {status}")]
    LocalStatus {
        status: StatusCode,
        #[source]
        source: grapt_api::LocalError,
    },
    #[error("the provider rejected this key")]
    ProviderKeyRejected,
    #[error("provider verification did not complete")]
    ProviderVerificationFailed,
    /// The service's own statement about an endpoint it could not connect.
    #[error("{0}")]
    EndpointRefused(String),
    #[error("no provider is connected to this profile yet; connect one with grapt login <provider>, then retry")]
    ProviderSetup,
    #[error("{}", grapt_api::wire::INTEGRATION_GOOGLE_ADC_MESSAGE)]
    GoogleAdcCredentials,
    #[error("{}", grapt_api::wire::INTEGRATION_AWS_CREDENTIALS_MESSAGE)]
    AwsCredentials,
    #[error("{}", grapt_api::wire::INTEGRATION_AZURE_CREDENTIALS_MESSAGE)]
    AzureCredentials,
    #[error("{}", grapt_api::wire::INTEGRATION_AWS_PROFILE_MESSAGE)]
    AwsProfileConfiguration,
    #[error("server returned HTTP status {status}: {detail}")]
    StatusDetail { status: StatusCode, detail: String },
    #[error("response body exceeded its finite {maximum}-byte bound")]
    ResponseTooLarge { maximum: usize },
    #[error("response was not the expected versioned DTO")]
    Decode,
    #[error("prompt text violates the API bound")]
    PromptBound,
    #[error("typed session identity could not be represented on the wire")]
    SessionWire,
    #[error("the service sent `{value}`, which is not a valid {what}; nothing was sent back")]
    InvalidIdentity { what: &'static str, value: String },
    #[error("event stream did not return text/event-stream")]
    EventContentType,
    #[error("event stream ended before terminal durable truth")]
    EventClosed,
    #[error("event stream frame exceeded its finite {maximum}-byte bound")]
    EventFrameTooLarge { maximum: usize },
    #[error("event stream frame was refused: {0}")]
    EventFrame(#[from] AdvisoryError),
    #[error("event stream exceeded its finite {maximum}-event decoded queue bound")]
    EventPendingBound { maximum: usize },
    #[error("spawned child has no process identity")]
    MissingChildPid,
    #[error("spawned child pid {expected} does not own discovered service pid {found}")]
    EmbeddedOwnerMismatch { expected: u32, found: u32 },
}

impl ApiClientError {
    /// The HTTP status the service refused with, however much of its answer
    /// was read.
    pub fn refused_status(&self) -> Option<StatusCode> {
        match self {
            Self::Status(status)
            | Self::LocalStatus { status, .. }
            | Self::StatusDetail { status, .. } => Some(*status),
            _ => None,
        }
    }
}

/// Why one event-stream frame was refused.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AdvisoryError {
    #[error("SSE frame is empty or exceeds its finite {maximum}-byte bound")]
    FrameBound { maximum: usize },
    #[error("SSE frame is not the exact message/data envelope")]
    FrameEnvelope,
    #[error("SSE event is not the closed typed event envelope")]
    EventEnvelope,
    #[error("SSE event kind is outside the admitted closure")]
    EventKind,
    #[error("SSE event identity is invalid")]
    EventIdentity,
    #[error("SSE event session identity is missing or invalid")]
    SessionIdentity,
    #[error("SSE durable reference is invalid for its event kind")]
    DurableReference,
}
