//! Credential placement and validation shared by leases and authentication.

/// The credential owner may retire future leases without exposing material.
/// Validation performs no provider request and never changes binding coordinates.
pub trait CredentialUseAuthority: Send + Sync {
    fn validate(&self) -> Result<(), CredentialError>;
}

/// How a route places its credential on the wire.
///
/// Closed and route-owned. There is no `Custom(String)` variant: a caller
/// cannot invent a header name, and no configuration surface selects one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialPlacement {
    GoogleApiKey,
    /// AWS Signature Version 4 over the final Bedrock request.
    AwsSigV4,
    /// Microsoft Entra ID authorization for native Azure resources.
    AzureEntra,
    /// Google application-default authorization for native Vertex.
    VertexAdc,
    /// `Authorization: Bearer <secret>`. OpenAI-shaped routes and explicitly
    /// destination-bound bearer Messages connections.
    BearerAuthorization,
    /// `x-api-key: <secret>`. The default native Messages authentication mode.
    AnthropicApiKey,
    /// A token for Cloudflare's native Responses or Messages gateway.
    CloudflareGateway,
}

/// A malformed credential injection, refused before any capability exists.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    #[error("the credential secret must not be empty")]
    SecretEmpty,
    /// A secret carrying a byte that cannot appear in an HTTP header value.
    ///
    /// Refused **here**, at injection, rather than at send: `reqwest` would
    /// reject the header later, and that failure would arrive as an opaque
    /// client error at the moment bytes were supposed to leave — indistinguishable
    /// from a transport fault, and classified as one. A credential that can
    /// never be placed is a configuration defect and says so.
    #[error("the credential secret contains a byte that cannot appear in an HTTP header value")]
    SecretNotHeaderSafe,
    #[error("credential destination is invalid")]
    InvalidDestination,
    #[error("credential is bound to a different destination")]
    DestinationMismatch,
    #[error("credential request could not be built")]
    InvalidRequest,
    #[error("connection was removed; connect a provider and pick a model")]
    Revoked,
    #[error("connection authority is unavailable")]
    UseAuthorityUnavailable,
    #[error("AWS Bedrock request signing failed")]
    AwsSigningFailed,
    /// The AWS credential service did not answer or was busy through every
    /// attempt; unlike a refused credential, a later attempt may succeed.
    #[error("the AWS credential service is temporarily unavailable")]
    AwsCredentialsTransient,
    #[error("Vertex ADC authorization failed")]
    VertexAuthFailed,
    #[error("Azure Entra authorization failed")]
    AzureAuthFailed,
}

impl CredentialError {
    /// Whether a later attempt may succeed without any change by the user.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::AwsCredentialsTransient => true,
            Self::SecretEmpty
            | Self::SecretNotHeaderSafe
            | Self::InvalidDestination
            | Self::DestinationMismatch
            | Self::InvalidRequest
            | Self::Revoked
            | Self::UseAuthorityUnavailable
            | Self::AwsSigningFailed
            | Self::VertexAuthFailed
            | Self::AzureAuthFailed => false,
        }
    }
}
