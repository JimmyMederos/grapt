//! Normalized provider-stream vocabulary for one physical attempt.
//!
//! # Scope
//!
//! This crate owns three things:
//!
//! 1. [`fragment::AttemptFragment`] — the closed alphabet adapters emit after
//!    normalizing provider bytes, plus its supporting vocabularies (finish
//!    reasons, failure classes, usage, tool execution owner).
//! 2. [`normalize::StreamValidator`] — the ordering rules that decide whether
//!    a fragment is legal at this point in the stream, and whether the attempt
//!    has yet produced visible output.
//! 3. `transport` and `routes` — the one governed transport and the four
//!    route families it serves: OpenAI Responses, ChatGPT/Codex, Anthropic
//!    Messages, and OpenAI-compatible chat completions (Grok). The transport
//!    owns what is transport (TLS, SSE framing, block ordinals, status
//!    classification, the capacity registry, the single send); each route owns
//!    only its own vendor vocabulary — request body, event meaning, finish
//!    mapping, usage reading.
//!
//!    Both modules are crate-private, so they are named here in prose rather
//!    than as doc links: a public link to a private module resolves to
//!    nothing a reader of these docs can open. Their public surface is the
//!    root re-exports [`ProviderAdapter`], [`ProviderOpen`] and
//!    [`ProviderStream`].
//!
//!    CORRECTION, recorded rather than silently rewritten: this list previously
//!    named `codex` as "the one governed transport for that route" and cited
//!    the master's crate-graph amendment, "no adapter may exceed one route
//!    family". The amendment is unchanged and still holds — each ROUTE decoder
//!    here serves exactly one family, and the Responses decoder's two families
//!    are one protocol reached at two endpoints. The transport beneath them is
//!    shared rather than copied per route.
//!
//! # Scope boundaries (deliberate non-ownership)
//!
//! - **No transport outside an adapter.** The alphabet and the validator open
//!   no socket and parse no vendor JSON; only [`codex`] does, and only for its
//!   one route.
//! - **No durable state.** Nothing here writes SQLite or emits events. The
//!   serialized session owner does that, synchronously, after this crate says
//!   the fragment is legal.
//! - **No channel.** The bounded `mpsc` handoff and its backpressure
//!   diagnostics belong to the attempt supervisor, not to the alphabet.
//! - **No retry bound.** The five-attempt cap is defined and enforced by
//!   `grapt_runtime::step::MAX_TOTAL_ATTEMPTS`, where `StepPolicy::new`
//!   refuses a larger value. This crate supplies two inputs to that policy and
//!   owns neither the bound nor the decision: class-level retry eligibility
//!   ([`fragment::ProviderFailureClass::is_retryable`]) and whether visible
//!   output has occurred ([`normalize::StreamValidator::visible_output`]).
//!
//!   CORRECTION, recorded rather than silently rewritten: this paragraph
//!   previously read "The five-attempt cap is folded from durable events by
//!   `grapt-execution`, which stays the single owner of that law." That was
//!   false in two ways — `grapt-execution` observes `max_retry_attempt` and
//!   compares it to nothing, and the cap lives in `grapt-runtime`. The same
//!   claim also appeared in `grapt-runtime`'s own crate doc and in the
//!   since-removed `grapt-execution`; the retry bound remains the runtime's
//!   responsibility.
//!
//! # No panics
//!
//! The oracle carries malformed provider fragments as `Effect.die` crash-class
//! defects at 30 sites, bypassing `Step.Failed`. The corrected expectation is
//! one typed failure. Accordingly this crate has
//! no panicking path outside of `#[cfg(test)]`: every rejection is a
//! [`normalize::StreamViolation`] carrying a typed
//! [`normalize::AttemptFailure`].

// Upstream copyright and MIT license: see THIRD_PARTY_NOTICES.md.
// Modified by Grapt: exact documented aliases replace the upstream version heuristic.
// Original source: the oracle's `anthropic-messages.ts`,
/// Native System support is a protocol property, not model issuance authority.
mod anthropic_model {
    use grapt_types::ModelRef;

    /// Whether the native Claude API accepts chronological System text for this model.
    /// Unknown aliases keep the legacy prefix path. Sonnet 5 is explicitly unsupported.
    /// <https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages>
    pub fn supports_anthropic_system_updates(model: &ModelRef) -> bool {
        named(model.provider().as_str(), model.model().as_str())
    }

    fn named(provider: &str, model: &str) -> bool {
        provider == "anthropic"
            && matches!(
                model,
                "claude-opus-5-6"
                    | "claude-opus-5-5"
                    | "claude-opus-4-8"
                    | "claude-opus-5"
                    | "claude-sonnet-5-5"
                    | "claude-haiku-5-5"
                    | "claude-fable-5-2"
                    | "claude-fable-5-1"
                    | "claude-mythos-5-1"
                    | "claude-fable-5"
                    | "claude-mythos-5"
            )
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn support_is_not_inferred_from_a_future_version_or_another_provider() {
            for model in [
                "claude-opus-5-6",
                "claude-opus-5-5",
                "claude-opus-4-8",
                "claude-sonnet-5-5",
            ] {
                assert!(named("anthropic", model));
                assert!(!named("other", model));
            }
            for model in [
                "claude-sonnet-5",
                "claude-opus-4-7",
                "claude-opus-6",
                "claude-live",
            ] {
                assert!(!named("anthropic", model));
            }
        }
    }
}
pub mod authority;
mod classify;
pub mod codex;
/// The opaque injected credential capability.
///
/// The boundary is an opaque injected credential capability only: no credential
/// storage or authority conversion.
///
/// # What "opaque injected capability" means here, mechanically
///
/// **Injected.** There is no constructor that reads a file, an environment
/// variable, a keychain or a credential store. The only way a secret enters
/// this crate is an explicit injection, called by the credential owner
/// that already holds the material. This crate therefore cannot be the thing
/// that leaks a store, because it cannot open one.
///
/// **Opaque.** [`ProviderCredential`] and [`CredentialLease`] derive nothing:
///
/// - no `Clone`, because a clonable capability is a reusable admission ticket
///   and the whole point of a per-attempt lease is that it is not;
/// - no `Debug`, because a formatter over a credential is a read channel —
///   `Secret<T>` already redacts, so the absent formatter is a second guard
///   rather than the only one;
/// - no `PartialEq`/`Eq`/`Hash`, because each is an offline equality oracle
///   over secret material (amendment §8.4: "There is no public raw SHA-256
///   secret fingerprint or other stable offline equality oracle");
/// - no `Serialize`, because a serialized capability is a leaked one.
///
/// "Same credential?" is answered by [`CredentialLease::credential_version`],
/// never by the material. Header material is read only by private placement.
/// Request-authentication material remains behind the injected credential owner;
/// this crate receives only the authenticated request.
///
/// **No authority conversion.** Holding this capability proves the caller was
/// given a credential. It does not decide which model, route or account the
/// attempt may use: that is the issuance the carrier checks
/// ([`crate::authority::ProviderAttemptCarrier`]'s `bind`, which is
/// crate-private for the reason recorded there), and a lease is one of the
/// coordinates checked *against* it, never a substitute for it. There is
/// deliberately no method here that returns a scope, a permission, a capability
/// set, or anything else a caller could treat as authorization.
///
/// # Placement is closed, and belongs to the route
///
/// Native Messages uses a closed API-key or bearer mode with the required
/// `anthropic-version` header. Bearer Messages additionally retains its complete
/// destination base on the credential. OpenAI-shaped routes use bearer tokens;
/// a configuration value cannot name an arbitrary authentication header.
pub mod credential {
    mod contract;
    mod material;
    pub use contract::{
        placement_for, CredentialError, CredentialPlacement, CredentialUseAuthority,
    };
    pub use material::{CredentialLease, ProviderCredential};
    /// An injected credential owner authenticates final request bytes without disclosing material.
    mod request_auth {
        use super::CredentialError;
        use std::{future::Future, pin::Pin};

        pub type RequestAuthenticationFuture<'a> =
            Pin<Box<dyn Future<Output = Result<reqwest::Request, CredentialError>> + Send + 'a>>;

        /// The credential owner resolves and authenticates; the provider cannot read its source.
        pub trait RequestAuthenticator: Send + Sync {
            fn authenticate(&self, request: reqwest::Request) -> RequestAuthenticationFuture<'_>;
        }
    }
    pub use request_auth::{RequestAuthenticationFuture, RequestAuthenticator};
    mod destination;
    mod messages;
    pub use messages::{messages_placement, MessagesAuthMode};
    mod renewal;
    pub use renewal::{
        CredentialOwner, CredentialRenewalFuture, CredentialRenewalRefusal, CredentialRevision,
        CurrentCredential,
    };

    #[cfg(test)]
    mod tests {
        use super::*;
        use grapt_types::{AccountId, CredentialVersion, Secret};

        fn account() -> AccountId {
            match AccountId::new("acct-1") {
                Some(account) => account,
                None => panic!("test account"),
            }
        }

        fn version() -> CredentialVersion {
            match CredentialVersion::new("v1") {
                Some(version) => version,
                None => panic!("test credential version"),
            }
        }

        fn inject(secret: &str) -> Result<ProviderCredential, CredentialError> {
            ProviderCredential::inject(
                account(),
                version(),
                CredentialPlacement::BearerAuthorization,
                Secret::new(secret.to_owned()),
            )
        }

        #[test]
        fn an_empty_secret_is_refused_at_injection() {
            assert_eq!(inject("").err(), Some(CredentialError::SecretEmpty));
        }

        #[test]
        fn a_control_byte_is_refused_at_injection_not_at_send() {
            // A newline in a header value is the classic header-injection shape.
            // Refusing at injection means the failure is a configuration defect
            // with a name, not an opaque client error at the moment bytes leave.
            assert_eq!(
                inject("sk-live\nx-evil: 1").err(),
                Some(CredentialError::SecretNotHeaderSafe)
            );
            assert_eq!(
                inject("sk-live\r\nhost: evil").err(),
                Some(CredentialError::SecretNotHeaderSafe)
            );
            assert_eq!(
                inject("sk\u{7f}live").err(),
                Some(CredentialError::SecretNotHeaderSafe)
            );
        }

        #[test]
        fn an_ordinary_secret_injects_and_leases() {
            let credential = match inject("sk-test-abc123") {
                Ok(credential) => credential,
                Err(error) => panic!("ordinary secret refused: {error}"),
            };
            assert_eq!(credential.account().as_str(), "acct-1");
            assert_eq!(credential.credential_version().as_str(), "v1");
            assert_eq!(
                credential.placement(),
                CredentialPlacement::BearerAuthorization
            );

            let lease = match credential.lease() {
                Ok(lease) => lease,
                Err(error) => panic!("lease refused: {error}"),
            };
            // The lease carries the SAME coordinates: the carrier compares these
            // against the issuance, so a lease that renamed them would make the
            // account and credential-version checks compare a value with itself.
            assert_eq!(lease.account().as_str(), "acct-1");
            assert_eq!(lease.credential_version().as_str(), "v1");
            assert_eq!(lease.placement(), CredentialPlacement::BearerAuthorization);
        }

        #[test]
        fn the_placement_travels_with_the_capability_and_is_not_chosen_later() {
            let credential = match ProviderCredential::inject(
                account(),
                version(),
                CredentialPlacement::AnthropicApiKey,
                Secret::new("sk-ant-test".to_owned()),
            ) {
                Ok(credential) => credential,
                Err(error) => panic!("anthropic secret refused: {error}"),
            };
            let lease = match credential.lease() {
                Ok(lease) => lease,
                Err(error) => panic!("lease refused: {error}"),
            };
            // There is no setter. A route cannot re-place a credential it was
            // handed, so an Anthropic key cannot be sent as a bearer token by a
            // caller that picked the wrong adapter — the capability decides.
            assert_eq!(lease.placement(), CredentialPlacement::AnthropicApiKey);
        }
    }
}
mod decode_sink;
#[cfg(any(test, feature = "deterministic-testkit"))]
pub mod deterministic;
pub mod disposition;
mod error_mask;
pub use error_mask::{MaskedErrorText, ERROR_TEXT_BYTES};
pub mod fragment;
mod gemini;
pub use gemini::gemini_accepts_thinking_level;
mod image_input;
mod watsonx;
pub use image_input::{
    ImageDetail, ImageMedia, InputImage, InputImages, MAX_IMAGE_ENCODED_BYTES, MAX_REQUEST_IMAGES,
};
pub mod normalize;
pub mod opener;
pub use anthropic_model::supports_anthropic_system_updates;

mod protocol;
mod replay;
mod replay_filter;
pub use replay_filter::drop_foreign_replays;
pub mod request;
pub use request::{CohereChatRequest, GoogleGeminiRequest};
mod request_effort;
mod request_encoding;
pub mod tool_eligibility;
#[cfg(any(test, feature = "loopback-testkit"))]
pub use replay::compaction_fixture_state;
pub use replay::{
    replace_tool_call, CompactionTarget, ProviderReplay, ReplayError, COMPACTION_MALFORMED,
    COMPACTION_OVERSIZE, MAX_COMPACTION_ITEM_BYTES,
};
pub use request::RequestEncodingError;
pub use request_encoding::RequestEncoding;
pub mod route;
/// One module per protocol family: what its bytes mean, and what its request
/// body looks like.
///
/// Only the selected adapter serializes its
/// request into HTTP bytes. It also owns request validation, auth/header
/// placement, stream decoding, raw finish mapping, usage accounting, and
/// provider-specific retry classification.
///
/// Each child owns exactly one route family's vendor vocabulary. Nothing here
/// opens a socket, allocates an ordinal, frames an event or classifies a status
/// code: those are [`crate::transport`], shared, because they are transport
/// rather than protocol.
///
/// # Bodies are built key by key
///
/// No `Serialize` derive, no `HashMap<String, Value>` from a caller, no
/// overlay. The oracle's transport carries an `http.body` overlay guarded by a
/// 40-name denylist (the oracle's `http.ts`) — the generic
/// bag the contract forbids — and it is deliberately not reproduced. A field
/// that a route does not support is not stripped here; it is unnameable in that
/// route's request type, and these builders are the second half of that law:
/// a type cannot stop a serializer inserting a key by string, so the emitted
/// key sets are asserted directly.
pub(crate) mod routes {
    pub(crate) mod anthropic;
    mod anthropic_input;
    mod anthropic_search;
    mod anthropic_tools;
    pub(crate) mod body;
    pub(crate) mod compat;
    mod compatible_input;
    mod image_content;
    pub(crate) mod request_fingerprint;
    pub(crate) mod request_validation;
    mod response_groups;
    pub(crate) mod responses;
    mod responses_terminal;

    #[cfg(test)]
    mod tests;

    #[cfg(test)]
    mod response_groups_tests;

    pub(crate) mod bedrock;
}
/// The provider-neutral transport core shared by every route adapter.
///
/// Only the selected adapter serializes its request into HTTP bytes. It also owns request validation,
/// auth/header placement, stream decoding, raw finish mapping, usage
/// accounting, and provider-specific retry classification.
///
/// Nothing here breaches that seal. This module owns the parts that are
/// **transport** rather than **protocol**: SSE framing, the bounded UTF-8
/// carry, block-ordinal allocation, and the HTTP-status/`Retry-After` mapping
/// into the one closed failure vocabulary. No vendor event name, no vendor JSON
/// key and no request body appears in this module or its children.
///
/// # Why a shared core and not four copies
///
/// The shared transport serves three routes beside Codex. Each of the two decoder
/// defects already recorded in this crate's history (a code point split across
/// a chunk boundary; a CRLF-framed event) is a transport defect that every
/// route would have to rediscover on its own bytes. One decoder means one place
/// for that law and one place to witness it.
pub(crate) mod transport {
    pub(crate) mod adapter;
    #[cfg(test)]
    mod boundaries;
    pub mod capture;
    pub(crate) mod client;
    mod client_pool;
    pub(crate) mod dispatch;
    pub(crate) mod error_text;
    #[cfg(test)]
    pub(crate) mod fixtures;
    mod gateway_headers;
    mod renewal;
    #[cfg(any(test, feature = "loopback-testkit"))]
    pub(crate) mod send_seam;
    pub(crate) mod slot;
    pub(crate) mod sse;
    pub(crate) mod stream;
    pub(crate) mod terminal_detail;

    mod eventstream;
    mod framing;

    /// Provider transport activity that never enters the conversation history.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ProviderActivity {
        WaitingForCooldown,
        CooldownFinished,
        Heartbeat,
    }

    pub type ProviderActivityObserver = std::sync::Arc<dyn Fn(ProviderActivity) + Send + Sync>;
}
pub mod usage;

pub use authority::{AttemptCustody, CarrierRefusal};
pub use codex::{CodexConfigError, CodexDeadlines, CodexError, CodexLimits};
pub use credential::{
    messages_placement, CredentialError, CredentialLease, CredentialOwner, CredentialPlacement,
    CredentialRenewalFuture, CredentialRenewalRefusal, CredentialRevision, CredentialUseAuthority,
    CurrentCredential, MessagesAuthMode, ProviderCredential, RequestAuthenticationFuture,
    RequestAuthenticator,
};
#[cfg(any(test, feature = "deterministic-testkit"))]
pub use deterministic::{AdapterError, AttemptStream, DeterministicAdapter, Script, ScriptBuilder};
pub use disposition::{AttemptDisposition, NoVisibleOutput};
pub use fragment::{
    AdapterState, AdapterStateTooLarge, AttemptFragment, BlockOrdinal, BoundedDetail,
    FailureClassification, FinishReason, NormalizedFinish, ProviderFailureClass, ToolExecution,
};
pub use normalize::{
    Accepted, AttemptFailure, BlockKind, IgnoredEvidence, StragglerKind, StreamValidator,
    StreamViolation,
};
pub use opener::{
    AttemptCapacity, AttemptOpenRefusal, AttemptOpener, AttemptReader, OpenedAttempt,
    OpenerCredential, MAX_PHYSICAL_ATTEMPT_ID_BYTES,
};
pub use request::{
    prefix_digest, AnthropicInstructionMode, AnthropicMessagesRequest, AnthropicPromptCache,
    BedrockConverseRequest, ChatGptCodexRequest, CodexInputItem, CodexReasoning, CodexToolText,
    CodexToolTextTooLarge, CodexTurn, CompatiblePromptCache, CompatibleProtocol,
    CompatibleReasoningReplay, InputMessage, MaxOutputTokens, MessageRole, OpenAiCompatibleRequest,
    OpenAiResponsesRequest, PromptCacheKey, PromptCacheKeyError, ProtocolFamily, ProviderRequest,
    ThinkingConfig, ToolChoice, ToolDefinition, ToolInputFormat, MAX_CODEX_TOOL_TEXT_BYTES,
    MAX_PROMPT_CACHE_KEY_BYTES,
};
pub use transport::{ProviderActivity, ProviderActivityObserver};
mod anthropic_web_search;
mod citations;
pub mod fallback;
mod native_search;
mod web_search;
pub use anthropic_web_search::{AnthropicWebSearchSpec, AnthropicWebSearchUsesError};
pub use grapt_config::service_tier::ServiceTier;

pub use classify::VendorCode;
pub use credential::placement_for;
/// Re-exported for the runtime consumer of [`opener::AttemptOpener::open`],
/// whose signature names it. `grapt-runtime` deliberately has no direct
/// `grapt-config` dependency edge; the opener's input type travels with the
/// opener.
pub use grapt_config::policy::{PhysicalAttemptAuthoritySnapshot, ToolName, ToolVisibility};
#[cfg(any(test, feature = "loopback-testkit"))]
pub use route::LoopbackBase;
pub use route::{
    credential_can_authenticate, credential_placement, family_default_endpoint, select_model,
    EndpointConfig, EndpointSource, ProviderEndpoint, ResolvedEndpoint, RouteConfigError,
};
pub use routes::request_fingerprint::{RequestDelta, RequestFingerprint};
pub use transport::adapter::{AttemptInput, ProviderAdapter, ProviderOpen};
/// The public capture seam for raw-byte storage consumers.
///
/// Re-exported at the crate root so an external consumer can name the types
/// without depending on the private transport module.
pub use transport::capture::{
    capture_exchange, AttemptCapture, CaptureEvent, CaptureExchange, CaptureLoss, CaptureOutcome,
};
pub use transport::dispatch::{
    DispatchObserver, DispatchRefusal, DispatchSample, DispatchSamples, DISPATCH_SAMPLE_CAPACITY,
    DISPATCH_USAGE_CAPACITY,
};
pub use transport::error_text::{MaskedTerminalFrame, ProviderErrorDetail, ProviderErrorText};
pub use transport::sse::MAX_FRAME_BYTES as MAX_PROVIDER_SSE_FRAME_BYTES;
pub use transport::stream::ProviderStream;
pub use transport::terminal_detail::TERMINAL_DETAIL_BYTES;
pub use usage::{
    TokenUsage, UsageNormalizationError, UsageNormalizationReason, UsageRoute, UsageWireField,
};
pub use web_search::{
    DomainFilter, WebSearchAccess, WebSearchContext, WebSearchDomainsError, WebSearchSpec,
};

mod effort;
pub use effort::{supports_anthropic_effort_updates, EffortMode, EffortPolicy, ReasoningEffort};

mod cohere;
/// Native Vertex Claude projection over the Anthropic stream decoder.
/// License and attribution notices are retained in THIRD_PARTY_NOTICES.md.
mod vertex_anthropic {
    use crate::AnthropicMessagesRequest;
    use serde_json::Value;

    pub(crate) fn url(base: &str, model: &str) -> Result<String, &'static str> {
        if model.is_empty()
            || model.len() > 256
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.@".contains(&b))
        {
            return Err("Vertex Claude model must be one bounded resource segment");
        }
        Ok(format!(
            "{}/{model}:streamRawPredict",
            base.trim_end_matches('/')
        ))
    }

    pub(crate) fn body(request: &AnthropicMessagesRequest) -> Result<Value, &'static str> {
        if request.web_search.is_some() {
            return Err("Vertex Claude supports client tools; use the application's web tools");
        }
        crate::routes::body::vertex_anthropic_body(request)
    }
}

// Continuation reads replay through the same bounded text carrier as tool output.
const _: () = assert!(AdapterState::MAX_BYTES <= MAX_CODEX_TOOL_TEXT_BYTES);
