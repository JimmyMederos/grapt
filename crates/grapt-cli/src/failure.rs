//! Typed command and API failures with stable process status codes.
use serde::Serialize;

pub use grapt_client::api::ApiClientError;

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

/// The process status an API failure ends a command with: a stable
/// classification, independent of server diagnostic wording.
impl From<&ApiClientError> for ExitClass {
    fn from(error: &ApiClientError) -> Self {
        match error {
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
        Self::caused_by(ExitClass::from(&error), error)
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
