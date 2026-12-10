//! Typed command and API failures with stable process status codes.
use http::StatusCode;
use serde::Serialize;
use thiserror::Error;

use crate::events::AdvisoryError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitClass {
    Success,
    Usage,
    NotFound,
    Refused,
    Discovery,
    Protocol,
    Remote,
    Authentication,
    Cancelled,
    Output,
    Child,
}

impl ExitClass {
    pub const fn code(self) -> u8 {
        match self {
            Self::Success => 0,
            Self::Usage => 2,
            Self::NotFound => 3,
            Self::Refused => 4,
            Self::Discovery => 10,
            Self::Protocol => 11,
            Self::Remote => 12,
            Self::Authentication => 13,
            Self::Cancelled => 130,
            Self::Output => 74,
            Self::Child => 71,
        }
    }
}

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
    /// Stable process classification, independent of server diagnostic wording.
    pub const fn exit_class(&self) -> ExitClass {
        match self {
            ApiClientError::Status(status)
            | ApiClientError::LocalStatus { status, .. }
            | ApiClientError::StatusDetail { status, .. } => match status.as_u16() {
                404 => ExitClass::NotFound,
                401 => ExitClass::Authentication,
                400..=499 => ExitClass::Refused,
                500..=599 => ExitClass::Remote,
                _ => ExitClass::Protocol,
            },
            ApiClientError::ProviderKeyRejected
            | ApiClientError::GoogleAdcCredentials
            | ApiClientError::AzureCredentials
            | ApiClientError::AwsCredentials
            | ApiClientError::AwsProfileConfiguration => ExitClass::Authentication,
            ApiClientError::ProviderVerificationFailed
            | ApiClientError::EndpointRefused(_)
            | ApiClientError::Transport(_)
            | ApiClientError::Local(_)
            | ApiClientError::TransportStalled { .. }
            | ApiClientError::EmbeddedServiceExited { .. }
            | ApiClientError::EventClosed => ExitClass::Remote,
            ApiClientError::InvalidEndpoint
            | ApiClientError::PromptBound
            | ApiClientError::ProviderSetup => ExitClass::Usage,
            ApiClientError::Tls(_)
            | ApiClientError::Build(_)
            | ApiClientError::Encode
            | ApiClientError::ResponseTooLarge { .. }
            | ApiClientError::Decode
            | ApiClientError::SessionWire
            | ApiClientError::InvalidIdentity { .. }
            | ApiClientError::EventContentType
            | ApiClientError::EventFrameTooLarge { .. }
            | ApiClientError::EventFrame(_)
            | ApiClientError::EventPendingBound { .. }
            | ApiClientError::MissingChildPid
            | ApiClientError::EmbeddedOwnerMismatch { .. } => ExitClass::Protocol,
        }
    }
}

pub use grapt_client::http::TransportFailure;

/// Why a host could not provide the service it took on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFailure {
    pub class: ExitClass,
    pub message: String,
}

#[derive(Clone)]
pub struct CommandFailure {
    class: ExitClass,
    message: String,
    source: Option<std::sync::Arc<dyn std::error::Error + Send + Sync>>,
}

impl std::fmt::Display for CommandFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The message already renders the cause, including any CLI context.
        f.write_str(&self.message)
    }
}

impl std::error::Error for CommandFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref().map(|source| source as _)
    }
}

impl std::fmt::Debug for CommandFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandFailure")
            .field("class", &self.class)
            .field("message", &self.message)
            .finish()
    }
}

impl PartialEq for CommandFailure {
    fn eq(&self, other: &Self) -> bool {
        self.class == other.class && self.message == other.message
    }
}

impl Eq for CommandFailure {}

impl CommandFailure {
    pub(crate) fn new(class: ExitClass, message: String) -> Self {
        Self {
            class,
            message,
            source: None,
        }
    }

    pub fn caused_by(
        class: ExitClass,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            class,
            message: source.to_string(),
            source: Some(std::sync::Arc::new(source)),
        }
    }

    pub(crate) fn with_message(self, message: String) -> Self {
        Self { message, ..self }
    }

    pub const fn exit_class(&self) -> ExitClass {
        self.class
    }

    pub(crate) fn into_exit_message(self) -> (ExitClass, String) {
        (self.class, self.message)
    }

    pub(crate) fn context(self, context: &str) -> Self {
        let message = format!("{context}: {}", self.message);
        self.with_message(message)
    }
}

impl From<(ExitClass, String)> for CommandFailure {
    fn from((class, message): (ExitClass, String)) -> Self {
        Self::new(class, message)
    }
}

impl From<ApiClientError> for CommandFailure {
    fn from(error: ApiClientError) -> Self {
        Self::caused_by(error.exit_class(), error)
    }
}

impl From<String> for CommandFailure {
    fn from(message: String) -> Self {
        Self::new(ExitClass::Usage, message)
    }
}

impl From<&str> for CommandFailure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}
