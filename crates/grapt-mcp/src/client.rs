//! Client-side transport for the pure `grapt-mcp` protocol domain.
//!
//! SSE parsing and recovery policy are independent of HTTP I/O. Callers retain
//! session identity, request correlation, permissions, and durable state.

mod active_time;
mod bridge;
mod error {
    //! Client-side MCP HTTP transport error vocabulary.

    /// Messages omit endpoint URLs, server bodies, and header values deliberately.
    #[derive(Debug, thiserror::Error)]
    pub enum HttpError {
        #[error("MCP endpoint must be HTTPS or an exact loopback HTTP address")]
        Endpoint,
        #[error("MCP transport limit must be between 1 byte and 1 MiB")]
        Limit,
        #[error("MCP TLS/client initialization failed")]
        Client,
        #[error("MCP HTTP exchange exceeded its deadline")]
        TimedOut,
        #[error("MCP HTTP transport failed; request outcome may be unknown")]
        Transport,
        #[error("MCP HTTP response status {0}")]
        Status(u16),
        #[error("MCP HTTP session expired; do not replay the pending request")]
        SessionExpired,
        #[error("MCP HTTP redirect is unsupported or leaves the configured origin")]
        Redirect,
        #[error("MCP HTTP headers are malformed, oversized, or change session identity")]
        Headers,
        #[error("MCP HTTP payload exceeds its bound")]
        Oversized,
        #[error("MCP HTTP payload is not a valid protocol message")]
        Protocol,
        #[error("MCP HTTP content type is unsupported")]
        ContentType,
        #[error("MCP authentication changed or requires sign-in; reconnect the server")]
        Authentication,
        /// Initial credential read failed before an authenticated send.
        #[error("MCP credential storage is unavailable; retry the request")]
        CredentialStorageUnavailable,
        /// Credential refresh could not read storage after a server rejected the first send.
        #[error("MCP credential storage is unavailable during refresh; retry the request")]
        CredentialRefreshStorageUnavailable,
        #[error("MCP HTTP session state is unavailable")]
        State,
        #[error("MCP transport needs a Tokio runtime and positive budgets within 24 hours")]
        RuntimeOrBudget,
        #[error(transparent)]
        Sse(#[from] crate::client::sse::SseDecodeError),
    }

    impl HttpError {
        pub(super) fn credential_storage_refused(&self) -> bool {
            matches!(
                self,
                Self::CredentialStorageUnavailable | Self::CredentialRefreshStorageUnavailable
            )
        }

        pub(super) fn can_reconnect_stream(&self) -> bool {
            self.credential_storage_refused()
                || matches!(self, Self::Transport | Self::Status(500..=599))
        }
    }
}
mod http;
pub mod oauth;
mod reconnect;
mod sse;

pub use active_time::{HumanWait, HumanWaitGuard};
pub(crate) use bridge::CredentialStorageRefusal;
pub use bridge::{connect, RemoteConnection, RemoteRead, RemoteTask, TransportBudgets};
pub use error::HttpError;
pub use http::auth::{BearerFuture, BearerLease, BearerProvider};
pub use http::{HttpClient, HttpReply, Incoming};
pub use reconnect::{ReconnectExhausted, ReconnectPolicy};
pub use sse::{SseDecodeError, SseDecoder, SseEvent};
