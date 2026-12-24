//! MCP transport, lifecycle, catalog projection and user-content conversion.
//! The application supplies roots, subscription effects, publication metadata,
//! live notifications and nested requests through explicit interfaces.
pub mod channel;
pub mod connection;
pub mod declaration;
pub mod entry;
pub mod publication;
pub mod startup;
pub mod startup_lease;
pub mod startup_trace;
pub mod timeouts;
pub mod user_content;

use crate::elicitation::{ElicitationError, FormSchemaError};
use grapt_store::{form::FormError, gateway::GatewayError, WriteError};
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("{0}")]
    Url(#[from] ElicitationError),
    #[error("URL elicitation was not negotiated")]
    UrlNotNegotiated,
    #[error("form elicitation was not negotiated")]
    FormNotNegotiated,
    #[error("{0}")]
    FormSchema(#[from] FormSchemaError),
    #[error("elicitation message absent or too long")]
    MessageBound,
    #[error("SSE subscriber registry is unavailable")]
    RecipientRegistry,
    #[error("elicitation has no live UI recipient")]
    NoRecipient,
    #[error("elicitation form identity")]
    FormId(#[source] grapt_types::IdError),
    #[error("elicitation identity")]
    ElicitationId,
    #[error("elicitation event identity")]
    EventId(#[source] grapt_types::IdError),
    #[error("elicitation answer is not an explicit accept or decline")]
    ConfirmDecision,
    #[error("{0}")]
    Election(#[from] WriteError),
    #[error("{0}")]
    Form(#[from] FormError),
    #[error("{0}")]
    SessionForm(#[source] Box<grapt_store::form::catalog::FormCatalogError>),
    #[error("{0}")]
    Gateway(#[from] GatewayError),
    #[error("inbox writer task failed: {0}")]
    WriterTask(#[source] tokio::task::JoinError),
    #[error("live elicitation disappeared")]
    FormMissing,
    #[error("live elicitation binding changed")]
    BindingChanged,
    #[error("elicitation lost its live owner")]
    OwnerLost,
    #[error("{answer}; {suspension}")]
    Settlement {
        #[source]
        answer: Box<RequestError>,
        suspension: Box<RequestError>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum RootsError {
    #[error("MCP roots custody unavailable")]
    CustodyUnavailable,
    #[error("an MCP root cannot be represented by a file URI")]
    InvalidUri,
    #[error("an MCP root URI exceeds its bound")]
    UriBound,
}

/// A nested server request keeps its asynchronous work scoped to the exchange.
pub type RequestFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, RequestError>> + Send + 'a>>;

/// Presentation of `-32042` URL interaction requirements scoped to one exchange.
pub type UrlRequirementsFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<crate::elicitation::UrlElicitationOutcome, RequestError>,
            > + Send
            + 'a,
    >,
>;

/// Application-owned workspace disclosure for one approved connection.
pub trait WorkspaceRoots: std::fmt::Debug + Send + Sync {
    fn response(&self) -> Result<Value, RootsError>;
    fn take_changed(&self) -> Result<bool, RootsError>;
}

/// Application-owned refresh hints; the protocol channel remains the sole reader.
pub trait CatalogNotifications: std::fmt::Debug + Send + Sync {
    fn accept(&self, notification: &Value);
    fn clear(&self, kind: crate::content::CatalogKind);
    fn changed(&self);
}
