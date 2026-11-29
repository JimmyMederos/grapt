//! Typed endpoint sources and route validation failures.

/// Which configuration level supplied the endpoint that was used.
///
/// Recorded rather than inferred. See the module note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointSource {
    /// An explicit per-attempt override. Highest precedence: a caller that
    /// names a base for one attempt means it.
    AttemptOverride,
    /// The deployment's configured base for this route family.
    ConfiguredProfile,
    /// The family's built-in default.
    FamilyDefault,
}

/// A base URL that failed validation, or a model the catalog does not carry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RouteConfigError {
    #[error("bearer Messages authentication requires an explicit Messages endpoint; reconnect and select its model")]
    MessagesAuthMismatch,
    #[error("the {level:?} endpoint must not be empty")]
    EndpointEmpty { level: EndpointSource },
    #[error("the {level:?} endpoint must use HTTPS or literal loopback HTTP without userinfo, query or fragment")]
    EndpointNotHttps { level: EndpointSource },
    #[error("this protocol family has no built-in default endpoint")]
    NoDefaultEndpoint,
    #[error(
        "the Cloudflare endpoint or protocol does not match its account, gateway and provider"
    )]
    CloudflareScopeMismatch,
    #[error("Connect watsonx with its IBM project before starting a request")]
    WatsonxProjectRequired,
    #[error("the catalog does not carry {provider}/{model}")]
    ModelNotInCatalog { provider: String, model: String },
}
