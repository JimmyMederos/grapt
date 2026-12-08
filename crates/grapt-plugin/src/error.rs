//! Shared error types for plugin supervision, package parsing, permission
//! admission, and generation validation.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PluginError {
    #[error("plugin runtime could not be inspected: {0}")]
    Runtime(String),
    #[error("plugin bridge could not start: {0}")]
    Spawn(String),
    #[error("plugin bridge protocol refused: {0}")]
    Protocol(String),
    /// A protocol refusal that keeps the typed bridge violation as its
    /// cause: the diagnostic is byte-identical to [`PluginError::Protocol`]
    /// rendered from the same violation text, and walking `source()` past
    /// the violation reaches its own cause — the decoder's or reader's
    /// error behind a malformed greeting or frame. The violation is shared
    /// by every exchange the closure settles, so it is an `Arc`; the walk
    /// still reaches the real leaf error beneath it.
    #[error("plugin bridge protocol refused: {0}")]
    ProtocolViolation(#[source] std::sync::Arc<BridgeError>),
    /// A refusal or failure that keeps its typed cause: the diagnostic is
    /// byte-identical to [`PluginError::Protocol`] rendered from the same
    /// text, and walking `source()` reaches the real cause — the teardown
    /// sweep's typed refusals, or the containment query's own error — that
    /// the string seam dropped. The cause is a trait object so this enum
    /// stays independent of the supervisor's private types.
    #[error("plugin bridge protocol refused: {0}")]
    ProtocolCause(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("plugin bridge timed out during {0}")]
    Timeout(&'static str),
    #[error("plugin bridge survived kill: {0}")]
    SurvivesKill(String),
    #[error("plugin bridge registration refused: {0}")]
    Registration(String),
    #[error("plugin generation is stale")]
    StaleGeneration,
    #[error("plugin invocation failed: {0}")]
    Invocation(String),
    #[error("plugin bridge state is poisoned")]
    Poisoned,
}

/// A Claude package refusal. Every variant except [`ClaudeError::JsonMalformed`]
/// is a local validation fact about package data: nothing in this domain
/// touches the filesystem or the network, so a refusal never claims an I/O or
/// transport cause. Each variant carries the exact diagnostic the original
/// string seam produced, byte for byte.
#[derive(Debug, Error)]
pub enum ClaudeError {
    // --- The one causal variant: a real decoder error, preserved. ---
    /// The package document is not decodable JSON; the decoder's own error is
    /// the cause. The user-facing diagnostic stays the fixed original.
    #[error("Claude plugin JSON is malformed")]
    JsonMalformed(#[source] serde_json::Error),

    // --- Identity and naming. ---
    #[error("plugin or marketplace name must be a bounded identifier")]
    Name,
    #[error("plugin requires name@marketplace")]
    PluginIdShape,
    #[error("plugin requires name")]
    MissingName,
    #[error("marketplace requires name")]
    MarketplaceMissingName,
    #[error("marketplace requires owner.name")]
    MarketplaceMissingOwner,
    #[error("entry has no name")]
    EntryMissingName,

    // --- Document and entry shape. ---
    #[error("Claude plugin JSON exceeds 1 MiB")]
    JsonTooLarge,
    #[error("Claude plugin JSON must be an object")]
    JsonNotObject,
    #[error("plugin entry must be an object")]
    EntryNotObject,
    #[error("Claude plugin field {} is not supported yet", .0.escape_debug())]
    UnsupportedField(String),
    #[error("marketplace strict must be boolean")]
    StrictNotBoolean,
    #[error("plugin has conflicting marketplace and plugin manifests")]
    ManifestConflict,
    #[error("disabled-by-default plugins require enable support in a later slice")]
    DisabledByDefaultUnsupported,
    #[error("marketplace requires plugins[]")]
    MarketplaceMissingPlugins,
    #[error("marketplace exceeds 1024 entries")]
    TooManyMarketplaceEntries,
    #[error("marketplace contains a duplicate plugin identity")]
    DuplicatePluginIdentity,

    // --- Component paths. ---
    #[error("plugin component path must start with ./")]
    PathMissingPrefix,
    #[error("plugin component path is not a bounded relative path")]
    PathUnbounded,
    #[error("plugin component path escapes its tree")]
    PathEscapesTree,

    // --- Commands. ---
    #[error("plugin exceeds 128 commands")]
    TooManyCommands,
    #[error("plugin exceeds 128 command sources")]
    TooManyCommandSources,
    #[error("inline command must be an object")]
    InlineCommandNotObject,
    #[error("inline command requires exactly one source or content")]
    InlineCommandSourceConflict,
    #[error("component paths require a path or at most 128 paths")]
    ComponentPathsShape,
    #[error("component path must be a string")]
    ComponentPathNotText,
    #[error("command {key} must be a string")]
    CommandFieldNotText { key: &'static str },

    // --- Hooks, skills, agents. ---
    #[error("plugin exceeds 128 hook sources")]
    TooManyHookSources,
    #[error("plugin exceeds 128 declared hook sources")]
    TooManyDeclaredHookSources,
    #[error("plugin hooks require JSON files")]
    HookNotJsonFile,
    #[error("plugin hooks require JSON paths or event objects")]
    HookNotPathOrObject,
    #[error("declared plugin agents must name Markdown files")]
    AgentNotMarkdown,

    // --- Plugin sources. ---
    #[error("plugin is not listed in this marketplace")]
    PluginNotListed,
    #[error("Grapt supports only relative directory plugin sources")]
    GitSourceUnsupported,
    #[error("plugin source must be a path or object")]
    SourceNotPathOrObject,
    #[error("plugin source object requires source")]
    SourceMissingKind,
    #[error("plugin source type is not supported yet")]
    SourceTypeUnsupported,
    #[error("plugin source requires {key}")]
    SourceRequiresKey { key: &'static str },
    #[error("marketplace Git source has more than one ref fragment")]
    MultipleRefFragments,
    #[error("marketplace Git URL has an unsupported protocol")]
    MarketplaceProtocolUnsupported,
    #[error("plugin git URL has an unsupported protocol")]
    GitProtocolUnsupported,
    #[error("plugin git ref must be text")]
    GitRefNotText,
    #[error("plugin git sha must be text")]
    GitShaNotText,
    #[error("plugin git sha must be a complete commit identity")]
    GitShaIncomplete,
    #[error("plugin git subdirectory must be relative")]
    GitSubdirNotRelative,
    #[error("plugin git {kind} must be a bounded operand")]
    OperandNotBounded { kind: &'static str },
    #[error("GitHub plugin repository requires owner/repo")]
    GitHubRepositoryShape,
}

/// A permission declaration refused by local validation. A refusal is a fact
/// about the declared document, never about a transport; the two variants
/// that wrap a real underlying error ([`AccessError::InvalidDeclaration`] and
/// [`AccessError::PathUnavailable`]) preserve it as the error cause.
#[derive(Debug, Error)]
pub enum AccessError {
    /// The permissions object is not the declared read/write/network shape;
    /// the JSON decoder's own error is the cause.
    #[error("plugin permissions must declare read/write path lists and network HTTP(S) origins")]
    InvalidDeclaration(#[source] serde_json::Error),
    #[error("plugin permissions exceed 64 filesystem roots or 64 network origins")]
    DeclarationBound,
    #[error("plugin network permissions require exact HTTP(S) origins without paths, queries or fragments")]
    OriginShape,
    #[error("plugin loopback test grant accepts only loopback IP literals or localhost")]
    LoopbackGrantNotLoopback,
    #[error("plugin permission path is empty, wildcarded or oversized")]
    PathShape,
    /// Canonicalization refused the declared path; the filesystem's own error
    /// is the cause. The diagnostic stays the fixed original.
    #[error(
        "plugin permission path is unavailable; create the intended directory before declaring it"
    )]
    PathUnavailable(#[source] std::io::Error),
    #[error("plugin permission cannot grant a filesystem root; declare the specific workspace directory")]
    PathIsRoot,
    /// The raw origin failed URL admission before the grant could judge it;
    /// the admission error keeps its own exact diagnostic and cause chain.
    #[error("{0}")]
    UrlAdmission(
        #[source]
        #[from]
        NetworkError,
    ),
}

/// A refusal or failure of the bounded HTTP(S) broker and its URL admission
/// seam. Failure classes stay distinct: a malformed request is never dumped
/// into a transport variant, and a policy refusal is never dumped into an
/// I/O variant. Where a real underlying error exists (the JSON decoder, the
/// base64 decoder, the URL parser, the HTTP/header builders, the TLS and
/// client builders, the resolver machinery), the typed error is preserved as
/// the cause; the user-facing diagnostic is always the exact original string.
#[derive(Debug, Error)]
pub enum NetworkError {
    // --- Request and URL validation (locally rejected, with causes). ---
    #[error("plugin_network_invalid: malformed fetch request")]
    MalformedRequest(#[source] serde_json::Error),
    #[error("plugin_network_invalid: malformed body encoding")]
    MalformedBody(#[source] base64::DecodeError),
    #[error("plugin_network_invalid: URL exceeds its bound or contains controls")]
    UrlUnbounded,
    #[error("plugin_network_invalid: use an absolute HTTP(S) URL")]
    UrlUnparseable(#[source] url::ParseError),
    #[error(
        "plugin_network_invalid: use a bounded HTTP(S) URL without credentials or wildcard hosts"
    )]
    UrlShape,
    #[error("plugin_network_invalid: missing host")]
    MissingHost,
    #[error("plugin_network_invalid: missing port")]
    MissingPort,
    /// The method bytes failed the parser; the parser's own error is the
    /// cause, directly on the `source()` walk. It rides as a trait object
    /// because `http::method::InvalidMethod` cannot be named without
    /// adding the http dependency, which would change Cargo.lock.
    #[error("plugin_network_method: invalid HTTP method")]
    InvalidMethod(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("plugin_network_headers: invalid header name")]
    InvalidHeaderName(#[source] reqwest::header::InvalidHeaderName),
    #[error("plugin_network_headers: invalid header value")]
    InvalidHeaderValue(#[source] reqwest::header::InvalidHeaderValue),

    // --- Policy refusals. ---
    /// A private, loopback, link-local, or metadata address; the public-host
    /// validator's own error is the cause.
    #[error(
        "plugin_network_blocked: private, loopback, link-local and metadata addresses are denied"
    )]
    BlockedAddress(#[source] grapt_tools::web::FetchError),
    /// The host is a domain the public-host validator refuses — a
    /// single-label name or a reserved suffix; the validator's own error is
    /// the cause. The diagnostic is the original blocked-host text, byte
    /// for byte.
    #[error(
        "plugin_network_blocked: private, loopback, link-local and metadata addresses are denied"
    )]
    BlockedDomain(#[source] grapt_tools::web::FetchError),
    #[error("plugin_network_denied: add {origin} to this plugin's permissions.network in user-global or launch-explicit configuration")]
    OriginDenied { origin: String },
    #[error("plugin_network_headers: routing, proxy and upgrade headers are denied")]
    RoutingHeadersDenied,
    #[error("plugin_network_method: only ordinary HTTP methods are supported; CONNECT and protocol upgrades are denied")]
    MethodDenied,
    #[error("plugin_network_upgrade: protocol upgrades are denied")]
    UpgradeDenied,

    // --- Bounds. ---
    #[error("plugin_network_headers: at most 64 headers and 16 KiB are permitted")]
    RequestHeadersBound,
    #[error("plugin_network_headers: response exceeds the header bound")]
    ResponseHeadersBound,
    #[error("plugin_network_headers: response header is not text")]
    ResponseHeaderNotText(#[source] reqwest::header::ToStrError),
    #[error("plugin_network_body: request body exceeds the broker bound")]
    RequestBodyBound,
    #[error("plugin_network_body: response body exceeds the broker bound")]
    ResponseBodyBound,

    // --- Unavailable broker machinery (with causes). ---
    #[error("plugin_network_unavailable: broker runtime could not start")]
    RuntimeUnavailable(#[source] std::io::Error),
    #[error("plugin_network_tls: protocol initialization failed")]
    TlsProtocol(#[source] rustls::Error),
    #[error("plugin_network_tls: trust initialization failed")]
    TlsTrust(#[source] rustls::Error),
    #[error("plugin_network_client: HTTP client could not start")]
    ClientUnavailable(#[source] reqwest::Error),
    #[error("plugin_network_dns: resolver closed")]
    ResolverClosed(#[source] tokio::sync::AcquireError),
    #[error("plugin_network_dns: resolver worker failed")]
    ResolverWorker(#[source] tokio::task::JoinError),

    // --- Transport (with causes). ---
    #[error("plugin_network_transport: HTTP exchange failed")]
    ExchangeFailed(#[source] reqwest::Error),
    #[error("plugin_network_transport: response body failed")]
    BodyFailed(#[source] reqwest::Error),
    #[error("plugin_network_dns: lookup failed")]
    LookupFailed(#[source] std::io::Error),
    #[error("plugin_network_dns: lookup requires 1..32 addresses")]
    LookupCount,

    // --- Lifecycle. ---
    #[error("plugin_network_timeout: HTTP exchange exceeded 30 seconds")]
    ExchangeTimeout(#[source] tokio::time::error::Elapsed),
    #[error("plugin_network_closed: this plugin call or generation is no longer live")]
    CallClosed,
    #[error("plugin_network_closed: this plugin call or generation was retired")]
    Retired,
    #[error("plugin_network_closed: this plugin generation is no longer live")]
    GenerationClosed,
}

/// A refusal or failure of the bridge transport: the newline-framed wire
/// protocol between the supervisor and one plugin bridge process, plus the
/// host-request admission path. The wire I/O variant preserves the reader's
/// own error; the greeting and frame variants preserve the JSON decoder's
/// own error inside their exact diagnostics.
#[derive(Debug, Error)]
pub enum BridgeError {
    /// A bridge read failed; the reader's own error is the cause and the
    /// exact diagnostic it rendered.
    #[error("{0}")]
    Io(#[source] std::io::Error),

    // --- Frame and greeting validation. ---
    #[error("bridge frame exceeds the frame bound")]
    FrameBound,
    #[error("bridge frame exceeds the frame bound before its terminator")]
    FrameBoundBeforeTerminator,
    #[error("plugin bridge closed its output inside a frame")]
    ClosedInsideFrame,
    #[error("plugin bridge greeting is malformed: {0}")]
    GreetingMalformed(#[source] serde_json::Error),
    #[error("plugin bridge greeting does not match this protocol version; reinstall Grapt so the bridge and supervisor agree")]
    GreetingMismatch,
    #[error("bridge frame is malformed: {0}")]
    FrameMalformed(#[source] serde_json::Error),

    // --- Reply identity. ---
    #[error("bridge reply identity does not match its generation")]
    ReplyIdentity,
    #[error("bridge reply correlation {0} is unknown, late, or duplicated")]
    UnknownReplyCorrelation(u64),
    #[error("plugin bridge channel is poisoned")]
    ChannelPoisoned,

    // --- Host request admission. ---
    #[error("plugin host request identity does not match the generation")]
    HostRequestIdentity,
    #[error("plugin host requests require a loaded plugin identity")]
    HostIdentityMissing,
    #[error("plugin call authority is not live on this plugin process")]
    HostAuthorityNotLive,
    /// A host-response write failed; the supervisor's own error keeps its
    /// exact diagnostic as this error's cause. Boxed because the two error
    /// enums reference each other — `PluginError::ProtocolViolation`
    /// carries a `BridgeError` — which would otherwise be an infinite-size
    /// cycle.
    #[error("{0}")]
    HostResponse(#[source] Box<PluginError>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use std::error::Error as _;
    use std::sync::Arc;

    /// Turns a fixture's expected failure into its error without `unwrap`.
    fn cause<T: std::fmt::Debug, E: std::fmt::Debug>(result: Result<T, E>) -> E {
        match result {
            Ok(value) => panic!("the fixture was expected to fail, got {value:?}"),
            Err(error) => error,
        }
    }

    /// Turns a fixture's expected success into its value without `unwrap`.
    fn ensure<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("the fixture was expected to succeed: {error:?}"),
        }
    }

    fn json_error() -> serde_json::Error {
        cause(serde_json::from_str::<serde_json::Value>("{"))
    }

    fn typed_deserialize_error() -> serde_json::Error {
        cause(serde_json::from_value::<Vec<String>>(
            serde_json::json!({"read": 3}),
        ))
    }

    fn io_error(code: i32) -> std::io::Error {
        std::io::Error::from_raw_os_error(code)
    }

    fn to_str_error() -> reqwest::header::ToStrError {
        // 0x80 and 0xff are valid header bytes but not valid UTF-8, so the
        // value reads as bytes yet refuses `to_str`.
        let value = ensure(reqwest::header::HeaderValue::from_bytes(&[0x80, 0xff]));
        cause(value.to_str().map(|_| ()))
    }

    fn current_thread_runtime() -> tokio::runtime::Runtime {
        ensure(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
        )
    }

    fn resolver_worker_error() -> tokio::task::JoinError {
        current_thread_runtime().block_on(async {
            let handle = tokio::spawn(std::future::pending::<()>());
            handle.abort();
            cause(handle.await)
        })
    }

    /// The real parser error from deterministically invalid method bytes,
    /// boxed exactly as the variant preserves it.
    fn invalid_method_parser_error() -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(cause(reqwest::Method::from_bytes(b"")))
    }

    /// A real `Elapsed` from a deterministically expired bound.
    fn elapsed_error() -> tokio::time::error::Elapsed {
        current_thread_runtime().block_on(async {
            cause(
                tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>()).await,
            )
        })
    }

    /// A real transport error from a deterministically closed port.
    fn transport_error() -> reqwest::Error {
        let runtime = current_thread_runtime();
        runtime.block_on(async {
            let listener = ensure(std::net::TcpListener::bind("127.0.0.1:0"));
            let address = ensure(listener.local_addr());
            drop(listener);
            use rustls_platform_verifier::BuilderVerifierExt as _;
            let tls = ensure(
                rustls::ClientConfig::builder_with_provider(Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .with_safe_default_protocol_versions(),
            );
            let tls = ensure(tls.with_platform_verifier()).with_no_client_auth();
            let client = ensure(
                reqwest::Client::builder()
                    .use_preconfigured_tls(tls)
                    .build(),
            );
            cause(client.get(format!("http://{address}/")).send().await)
        })
    }

    /// Asserts each error renders its exact original diagnostic.
    fn assert_diagnostics<T: std::fmt::Display>(pairs: &[(T, &str)]) {
        for (error, expected) in pairs {
            assert_eq!(error.to_string(), *expected);
        }
    }

    /// One `variant => exact diagnostic` line per pinned variant.
    macro_rules! pin_diagnostics {
        ($($error:expr => $expected:literal),* $(,)?) => {
            assert_diagnostics(&[$( ($error, $expected), )*])
        };
    }

    /// True when the error carries its real underlying cause.
    fn has_cause(error: impl std::error::Error) -> bool {
        error.source().is_some()
    }

    #[test]
    fn every_claude_variant_renders_its_exact_original_diagnostic() {
        pin_diagnostics![
            ClaudeError::JsonMalformed(json_error()) => "Claude plugin JSON is malformed",
            ClaudeError::Name => "plugin or marketplace name must be a bounded identifier",
            ClaudeError::PluginIdShape => "plugin requires name@marketplace",
            ClaudeError::MissingName => "plugin requires name",
            ClaudeError::MarketplaceMissingName => "marketplace requires name",
            ClaudeError::MarketplaceMissingOwner => "marketplace requires owner.name",
            ClaudeError::EntryMissingName => "entry has no name",
            ClaudeError::JsonTooLarge => "Claude plugin JSON exceeds 1 MiB",
            ClaudeError::JsonNotObject => "Claude plugin JSON must be an object",
            ClaudeError::EntryNotObject => "plugin entry must be an object",
            ClaudeError::UnsupportedField("weird\u{7}field".to_owned()) => "Claude plugin field weird\\u{7}field is not supported yet",
            ClaudeError::StrictNotBoolean => "marketplace strict must be boolean",
            ClaudeError::ManifestConflict => "plugin has conflicting marketplace and plugin manifests",
            ClaudeError::DisabledByDefaultUnsupported => "disabled-by-default plugins require enable support in a later slice",
            ClaudeError::MarketplaceMissingPlugins => "marketplace requires plugins[]",
            ClaudeError::TooManyMarketplaceEntries => "marketplace exceeds 1024 entries",
            ClaudeError::DuplicatePluginIdentity => "marketplace contains a duplicate plugin identity",
        ];
        pin_diagnostics![
            ClaudeError::PathMissingPrefix => "plugin component path must start with ./",
            ClaudeError::PathUnbounded => "plugin component path is not a bounded relative path",
            ClaudeError::PathEscapesTree => "plugin component path escapes its tree",
            ClaudeError::TooManyCommands => "plugin exceeds 128 commands",
            ClaudeError::TooManyCommandSources => "plugin exceeds 128 command sources",
            ClaudeError::InlineCommandNotObject => "inline command must be an object",
            ClaudeError::InlineCommandSourceConflict => "inline command requires exactly one source or content",
            ClaudeError::ComponentPathsShape => "component paths require a path or at most 128 paths",
            ClaudeError::ComponentPathNotText => "component path must be a string",
            ClaudeError::CommandFieldNotText { key: "source" } => "command source must be a string",
            ClaudeError::TooManyHookSources => "plugin exceeds 128 hook sources",
            ClaudeError::TooManyDeclaredHookSources => "plugin exceeds 128 declared hook sources",
            ClaudeError::HookNotJsonFile => "plugin hooks require JSON files",
            ClaudeError::HookNotPathOrObject => "plugin hooks require JSON paths or event objects",
            ClaudeError::AgentNotMarkdown => "declared plugin agents must name Markdown files",
            ClaudeError::PluginNotListed => "plugin is not listed in this marketplace",
            ClaudeError::GitSourceUnsupported => "Grapt supports only relative directory plugin sources",
            ClaudeError::SourceNotPathOrObject => "plugin source must be a path or object",
            ClaudeError::SourceMissingKind => "plugin source object requires source",
            ClaudeError::SourceTypeUnsupported => "plugin source type is not supported yet",
            ClaudeError::SourceRequiresKey { key: "repo" } => "plugin source requires repo",
            ClaudeError::MultipleRefFragments => "marketplace Git source has more than one ref fragment",
            ClaudeError::MarketplaceProtocolUnsupported => "marketplace Git URL has an unsupported protocol",
            ClaudeError::GitProtocolUnsupported => "plugin git URL has an unsupported protocol",
            ClaudeError::GitRefNotText => "plugin git ref must be text",
            ClaudeError::GitShaNotText => "plugin git sha must be text",
            ClaudeError::GitShaIncomplete => "plugin git sha must be a complete commit identity",
            ClaudeError::GitSubdirNotRelative => "plugin git subdirectory must be relative",
            ClaudeError::OperandNotBounded { kind: "URL" } => "plugin git URL must be a bounded operand",
            ClaudeError::GitHubRepositoryShape => "GitHub plugin repository requires owner/repo",
        ];
    }

    #[test]
    fn claude_validation_failures_never_claim_a_cause() {
        // A validation refusal is a local fact; only the decoder variant has
        // a cause, and that cause is the real decoder error.
        assert!(!has_cause(ClaudeError::Name));
        assert!(!has_cause(ClaudeError::PathEscapesTree));
        assert!(has_cause(ClaudeError::JsonMalformed(json_error())));
    }

    #[test]
    fn every_access_variant_renders_its_exact_original_diagnostic() {
        pin_diagnostics![
            AccessError::InvalidDeclaration(typed_deserialize_error()) => "plugin permissions must declare read/write path lists and network HTTP(S) origins",
            AccessError::DeclarationBound => "plugin permissions exceed 64 filesystem roots or 64 network origins",
            AccessError::OriginShape => "plugin network permissions require exact HTTP(S) origins without paths, queries or fragments",
            AccessError::LoopbackGrantNotLoopback => "plugin loopback test grant accepts only loopback IP literals or localhost",
            AccessError::PathShape => "plugin permission path is empty, wildcarded or oversized",
            AccessError::PathUnavailable(io_error(2)) => "plugin permission path is unavailable; create the intended directory before declaring it",
            AccessError::PathIsRoot => "plugin permission cannot grant a filesystem root; declare the specific workspace directory",
            AccessError::UrlAdmission(NetworkError::UrlUnbounded) => "plugin_network_invalid: URL exceeds its bound or contains controls",
        ];
    }

    #[test]
    fn access_causal_variants_preserve_their_underlying_errors() {
        let invalid = AccessError::InvalidDeclaration(typed_deserialize_error());
        assert!(has_cause(invalid));
        assert!(has_cause(AccessError::PathUnavailable(io_error(2))));
        let unparseable = NetworkError::UrlUnparseable(cause(url::Url::parse("not a url")));
        let admission = AccessError::UrlAdmission(unparseable);
        assert!(has_cause(admission));
    }

    #[test]
    fn every_network_variant_renders_its_exact_original_diagnostic() {
        // ResolverClosed is deliberately absent: `tokio::sync::AcquireError`
        // has no public constructor, and the static broker semaphore is never
        // closed, so no honest fixture exists for it. Its diagnostic is the
        // fixed literal on the variant.
        let malformed_body = cause(base64::engine::general_purpose::STANDARD.decode("!!!!"));
        let bad_header_name = cause(reqwest::header::HeaderName::from_bytes(b"bad name"));
        let bad_header_value = cause(reqwest::header::HeaderValue::from_str("bad\u{7}value"));
        let bad_client = cause(
            reqwest::Client::builder()
                .user_agent("bad\u{7}agent")
                .build(),
        );
        let origin_denied = NetworkError::OriginDenied {
            origin: "https://api.example".to_owned(),
        };
        pin_diagnostics![
            NetworkError::MalformedRequest(json_error()) => "plugin_network_invalid: malformed fetch request",
            NetworkError::MalformedBody(malformed_body) => "plugin_network_invalid: malformed body encoding",
            NetworkError::UrlUnbounded => "plugin_network_invalid: URL exceeds its bound or contains controls",
            NetworkError::UrlUnparseable(cause(url::Url::parse("not a url"))) => "plugin_network_invalid: use an absolute HTTP(S) URL",
            NetworkError::UrlShape => "plugin_network_invalid: use a bounded HTTP(S) URL without credentials or wildcard hosts",
            NetworkError::MissingHost => "plugin_network_invalid: missing host",
            NetworkError::MissingPort => "plugin_network_invalid: missing port",
            NetworkError::InvalidMethod(invalid_method_parser_error()) => "plugin_network_method: invalid HTTP method",
            NetworkError::InvalidHeaderName(bad_header_name) => "plugin_network_headers: invalid header name",
            NetworkError::InvalidHeaderValue(bad_header_value) => "plugin_network_headers: invalid header value",
            NetworkError::BlockedAddress(grapt_tools::web::FetchError::Address) => "plugin_network_blocked: private, loopback, link-local and metadata addresses are denied",
            NetworkError::BlockedDomain(grapt_tools::web::FetchError::Url) => "plugin_network_blocked: private, loopback, link-local and metadata addresses are denied",
            origin_denied => "plugin_network_denied: add https://api.example to this plugin's permissions.network in user-global or launch-explicit configuration",
            NetworkError::RoutingHeadersDenied => "plugin_network_headers: routing, proxy and upgrade headers are denied",
            NetworkError::MethodDenied => "plugin_network_method: only ordinary HTTP methods are supported; CONNECT and protocol upgrades are denied",
            NetworkError::UpgradeDenied => "plugin_network_upgrade: protocol upgrades are denied",
            NetworkError::RequestHeadersBound => "plugin_network_headers: at most 64 headers and 16 KiB are permitted",
            NetworkError::ResponseHeadersBound => "plugin_network_headers: response exceeds the header bound",
            NetworkError::ResponseHeaderNotText(to_str_error()) => "plugin_network_headers: response header is not text",
            NetworkError::RequestBodyBound => "plugin_network_body: request body exceeds the broker bound",
            NetworkError::ResponseBodyBound => "plugin_network_body: response body exceeds the broker bound",
            NetworkError::RuntimeUnavailable(io_error(12)) => "plugin_network_unavailable: broker runtime could not start",
            NetworkError::TlsProtocol(rustls::Error::NoCertificatesPresented) => "plugin_network_tls: protocol initialization failed",
            NetworkError::TlsTrust(rustls::Error::NoCertificatesPresented) => "plugin_network_tls: trust initialization failed",
            NetworkError::ClientUnavailable(bad_client) => "plugin_network_client: HTTP client could not start",
            NetworkError::ResolverWorker(resolver_worker_error()) => "plugin_network_dns: resolver worker failed",
            NetworkError::ExchangeFailed(transport_error()) => "plugin_network_transport: HTTP exchange failed",
            NetworkError::BodyFailed(transport_error()) => "plugin_network_transport: response body failed",
            NetworkError::LookupFailed(io_error(8)) => "plugin_network_dns: lookup failed",
            NetworkError::LookupCount => "plugin_network_dns: lookup requires 1..32 addresses",
            NetworkError::ExchangeTimeout(elapsed_error()) => "plugin_network_timeout: HTTP exchange exceeded 30 seconds",
            NetworkError::CallClosed => "plugin_network_closed: this plugin call or generation is no longer live",
            NetworkError::Retired => "plugin_network_closed: this plugin call or generation was retired",
            NetworkError::GenerationClosed => "plugin_network_closed: this plugin generation is no longer live",
        ];
    }

    #[test]
    fn network_causal_variants_preserve_their_underlying_errors() {
        let malformed_body = cause(base64::engine::general_purpose::STANDARD.decode("!!!!"));
        assert!(has_cause(NetworkError::MalformedRequest(json_error())));
        assert!(has_cause(NetworkError::MalformedBody(malformed_body)));
        let unparseable = NetworkError::UrlUnparseable(cause(url::Url::parse("not a url")));
        assert!(has_cause(unparseable));
        assert!(has_cause(NetworkError::RuntimeUnavailable(io_error(12))));
        let blocked = NetworkError::BlockedAddress(grapt_tools::web::FetchError::Address);
        assert!(has_cause(blocked));
        let blocked_domain = NetworkError::BlockedDomain(grapt_tools::web::FetchError::Url);
        assert!(has_cause(blocked_domain));
        assert!(has_cause(NetworkError::InvalidMethod(
            invalid_method_parser_error()
        )));
        assert!(has_cause(NetworkError::ExchangeTimeout(elapsed_error())));
        // Policy refusals and bounds are local facts; they claim no cause.
        assert!(!has_cause(NetworkError::UpgradeDenied));
        assert!(!has_cause(NetworkError::ResponseBodyBound));
        assert!(!has_cause(NetworkError::GenerationClosed));
    }

    #[test]
    fn an_invalid_method_keeps_the_parser_error_directly_on_the_source_walk() -> Result<(), String>
    {
        let error = NetworkError::InvalidMethod(invalid_method_parser_error());
        let source = error.source().ok_or("the parser error is the cause")?;
        // The io wrapper is gone: the leaf is the parser's own error.
        assert!(source.downcast_ref::<std::io::Error>().is_none());
        let parser = cause(reqwest::Method::from_bytes(b"bad method"));
        assert_eq!(source.to_string(), parser.to_string());
        Ok(())
    }

    #[test]
    fn every_bridge_variant_renders_its_exact_original_diagnostic() {
        let greeting = json_error();
        let greeting_expected = format!("plugin bridge greeting is malformed: {greeting}");
        let frame = json_error();
        let frame_expected = format!("bridge frame is malformed: {frame}");
        // Raw OS error 5 is EIO on Unix and ERROR_ACCESS_DENIED on
        // Windows; Windows renders the code's text through the
        // locale-dependent FormatMessageW, so the pin compares against the
        // platform's own rendering of the same code and holds on every
        // locale.
        let io_pin = std::io::Error::from_raw_os_error(5).to_string();
        assert_eq!(BridgeError::Io(io_error(5)).to_string(), io_pin);
        pin_diagnostics![
            BridgeError::FrameBound => "bridge frame exceeds the frame bound",
            BridgeError::FrameBoundBeforeTerminator => "bridge frame exceeds the frame bound before its terminator",
            BridgeError::ClosedInsideFrame => "plugin bridge closed its output inside a frame",
            BridgeError::ReplyIdentity => "bridge reply identity does not match its generation",
            BridgeError::UnknownReplyCorrelation(7) => "bridge reply correlation 7 is unknown, late, or duplicated",
            BridgeError::ChannelPoisoned => "plugin bridge channel is poisoned",
            BridgeError::HostRequestIdentity => "plugin host request identity does not match the generation",
            BridgeError::HostIdentityMissing => "plugin host requests require a loaded plugin identity",
            BridgeError::HostAuthorityNotLive => "plugin call authority is not live on this plugin process",
            BridgeError::HostResponse(Box::new(PluginError::Protocol("fixture refusal".to_owned()))) => "plugin bridge protocol refused: fixture refusal",
        ];
        // The two embedded-decoder diagnostics render the decoder's own text
        // exactly as the original `format!` sites did.
        assert_eq!(
            BridgeError::GreetingMalformed(greeting).to_string(),
            greeting_expected
        );
        assert_eq!(
            BridgeError::FrameMalformed(frame).to_string(),
            frame_expected
        );
    }

    #[test]
    fn a_protocol_violation_renders_the_original_text_and_walks_to_the_cause() {
        let greeting = json_error();
        let greeting_text = greeting.to_string();
        let violation_text = format!("plugin bridge greeting is malformed: {greeting_text}");
        let expected = format!("plugin bridge protocol refused: {violation_text}");
        let error = PluginError::ProtocolViolation(std::sync::Arc::new(
            BridgeError::GreetingMalformed(greeting),
        ));
        // Byte-identical to the Protocol text the string seam produced.
        assert_eq!(error.to_string(), expected);
        // The first hop is the violation itself, rendered exactly; the
        // second hop is the decoder's own error.
        assert_eq!(
            error.source().map(ToString::to_string).as_deref(),
            Some(violation_text.as_str())
        );
        let decoder = error
            .source()
            .and_then(|source| source.source())
            .and_then(|source| source.downcast_ref::<serde_json::Error>());
        assert!(decoder.is_some());
    }

    #[test]
    fn bridge_causal_variants_preserve_their_underlying_errors() {
        assert!(has_cause(BridgeError::Io(io_error(5))));
        assert!(has_cause(BridgeError::GreetingMalformed(json_error())));
        assert!(has_cause(BridgeError::FrameMalformed(json_error())));
        assert!(has_cause(BridgeError::HostResponse(Box::new(
            PluginError::Poisoned
        ))));
    }
}
