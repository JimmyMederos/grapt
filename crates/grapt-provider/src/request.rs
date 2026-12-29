//! Provider request boundary — one named request type per protocol family.
//!
//! # The defect this closes
//!
//! The oracle builds one generic body and then *removes* fields the route
//! cannot accept. The oracle's `openai-responses.ts:122`:
//!
//! ```text
//! const { max_output_tokens: _maxOutputTokens, ...withoutMaxOutputTokens } = body
//! return {
//!   ...(supportsMaxOutputTokens === false ? withoutMaxOutputTokens : body),
//! ```
//!
//! The removal is driven by a runtime compatibility flag, and the guard is a
//! test asserting absence — the oracle's `model-resolver.test.ts:405`:
//! `expect(prepared.body).not.toHaveProperty("max_output_tokens")`. That is a
//! recurring regression: nothing stops the field being reintroduced upstream,
//! and the only thing standing between it and the wire is a destructuring
//! line someone must remember to keep.
//!
//! The contract is explicit: "The existing oracle regression
//! proves why an assertion that a serializer strips the field is weaker." So
//! here the field is not stripped — on the Codex route it **does not exist**.
//! [`ChatGptCodexRequest`] has no `max_output_tokens` member, so the
//! regression is a compile error rather than a test someone can delete.
//!
//! # Forbidden by contract, and absent here
//!
//! Generic optional parameter bags, flattened provider maps, post-hoc
//! request-key deletion, JSON merge patches at the provider boundary, and
//! `HashMap<String, serde_json::Value>` request surfaces. There is deliberately
//! no `extra`, `options`, or `provider_metadata` field anywhere in this module.
//!
//! # Scope
//!
//! The field sets below contain the parameters the first fixtures
//! actually exercise plus the ones that differ between routes, which is what
//! makes the boundary meaningful. Each adapter extends its own type as its
//! fixtures demand. Growth happens per-route, never through a shared bag.
//!
//! Serialization is not here. The contract reserves it: "The selected adapter
//! alone may serialize its request into HTTP bytes."

mod cache;
mod data;
mod prefix;
/// History tool-call arguments in the shape every provider accepts.
///
/// A model can emit call arguments that are not a JSON object, for example when
/// its output is cut off mid-string. That call already failed as a tool error,
/// and history keeps its text as emitted. Providers parse replayed arguments and
/// refuse the whole request when they are not an object, so the routes project
/// unrecoverable arguments as a marker object instead. The marker tells the
/// model why its earlier call failed, and the session can continue.
mod tool_arguments {
    use super::data::CodexToolText;
    use serde_json::Value;

    /// Sent in place of history arguments that are not a JSON object.
    const INVALID_ARGUMENTS: &str = r#"{"_invalid_arguments_truncated":true}"#;

    impl CodexToolText {
        /// The arguments as a JSON object, or `None` when they are not one.
        pub(crate) fn object(&self) -> Option<Value> {
            serde_json::from_str(self.recovered_object.as_deref().unwrap_or(self.as_str()))
                .ok()
                .filter(Value::is_object)
        }

        /// String routes require parseable object text too. Keep valid text
        /// verbatim, and use the same syntax recovery as object routes.
        pub(crate) fn object_text(&self) -> &str {
            if self.object().is_some() {
                self.recovered_object.as_deref().unwrap_or(self.as_str())
            } else {
                INVALID_ARGUMENTS
            }
        }

        /// The arguments as a JSON object, or the [`INVALID_ARGUMENTS`] marker.
        pub(crate) fn object_value(&self) -> Value {
            self.object().unwrap_or_else(invalid_value)
        }
    }

    /// [`INVALID_ARGUMENTS`] as a value.
    fn invalid_value() -> Value {
        serde_json::json!({ "_invalid_arguments_truncated": true })
    }
}

pub use crate::protocol::{AnthropicInstructionMode, CompatibleProtocol, ProtocolFamily};
pub use cache::{PromptCacheKey, PromptCacheKeyError, MAX_PROMPT_CACHE_KEY_BYTES};
pub use data::{
    AnthropicMessagesRequest, AnthropicPromptCache, BedrockConverseRequest, ChatGptCodexRequest,
    CodexInputItem, CodexReasoning, CodexToolText, CodexToolTextTooLarge, CodexTurn,
    CohereChatRequest, CompatiblePromptCache, CompatibleReasoningReplay, GoogleGeminiRequest,
    InputMessage, MaxOutputTokens, MessageRole, OpenAiCompatibleRequest, OpenAiResponsesRequest,
    ProviderRequest, ThinkingConfig, ToolChoice, ToolDefinition, ToolInputFormat,
    MAX_CODEX_TOOL_TEXT_BYTES,
};
pub use prefix::prefix_digest;

/// Why a request could not be sized for send.
///
/// - [`RequestEncodingError::Refused`] — the request was refused while its
///   body was built for this encoding, or its image estimate overflowed:
///   validation, not I/O.
/// - [`RequestEncodingError::Io`] — the sizing writer failed: the encoded
///   request exceeded its byte bound, or serialization failed against the
///   writer. The serde failure is kept as the cause.
#[derive(Debug, thiserror::Error)]
pub enum RequestEncodingError {
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    Body(&'static str),
    #[error("Cloudflare scope does not match the request protocol")]
    CloudflareScopeMismatch,
    #[error("Cloudflare does not support this protocol")]
    CloudflareUnsupportedProtocol,
    #[error("the model does not belong to the selected Cloudflare provider")]
    CloudflareModel(#[source] grapt_types::cloudflare::CloudflareModelError),
    #[error("{0}")]
    Io(#[source] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_types::{
        BaseModelId, ModelCatalog, ModelCatalogRecord, ModelCatalogVersion, ModelFamilyId, ModelId,
        ModelRef, ProviderId, SessionId,
    };

    fn model(provider: &str, model: &str) -> ModelRef {
        // Mechanical migration, non-authorizing: the catalog is the authority
        // on base model and family, so a test target comes from a one-row
        // release rather than from coordinates asserted here.
        match (
            ProviderId::new(provider),
            ModelId::new(model),
            BaseModelId::new(model),
            ModelFamilyId::new(provider),
            ModelCatalogVersion::new("test-catalog"),
        ) {
            (Some(provider), Some(model), Some(base_model), Some(family), Some(version)) => {
                let record = ModelCatalogRecord::new(
                    provider.clone(),
                    model.clone(),
                    base_model,
                    family,
                    None,
                );
                let catalog = match ModelCatalog::load(version, vec![record]) {
                    Some(catalog) => catalog,
                    None => panic!("test catalog"),
                };
                match catalog.entry(&provider, &model, None) {
                    Some(entry) => ModelRef::from_catalog(entry),
                    None => panic!("catalog entry"),
                }
            }
            _ => panic!("test model coordinates must be non-empty"),
        }
    }

    fn hello() -> Vec<InputMessage> {
        vec![InputMessage {
            role: MessageRole::User,
            content: "Hello".into(),
        }]
    }

    #[test]
    fn codex_request_is_constructible_without_a_token_bound() {
        // The whole point: the Codex route carries no max_output_tokens, and
        // building a valid request does not require working around its
        // absence. Probe 04 proves the field cannot be added.
        let request = ProviderRequest::ChatGptCodex(ChatGptCodexRequest {
            model: model("openai", "gpt-5-codex"),
            input: hello().into_iter().map(Into::into).collect(),
            prompt_cache_key: None,
            tools: Vec::new(),
            web_search: None,
            tool_choice: None,
            reasoning: Default::default(),
            turn: Default::default(),
        });
        assert_eq!(request.family(), ProtocolFamily::ChatGptCodex);
        assert_eq!(request.model().provider().as_str(), "openai");
        assert!(request.tools().is_empty());
    }

    #[test]
    fn openai_responses_route_does_carry_the_bound() {
        // The field is not banned globally — it is banned on the route that
        // rejects it. A blanket removal would be a different (wrong) fix.
        let bound = MaxOutputTokens::new(4096);
        assert!(bound.is_some());
        let request = OpenAiResponsesRequest {
            model: model("openai", "gpt-5"),
            input: hello().into_iter().map(Into::into).collect(),
            prompt_cache_key: None,
            max_output_tokens: bound,
            tools: Vec::new(),
            web_search: None,
            tool_choice: None,
        };
        assert_eq!(
            request.max_output_tokens.map(MaxOutputTokens::value),
            Some(4096)
        );
    }

    #[test]
    fn zero_output_tokens_is_unrepresentable() {
        assert_eq!(MaxOutputTokens::new(0), None);
        assert_eq!(MaxOutputTokens::new(1).map(MaxOutputTokens::value), Some(1));
    }

    #[test]
    fn project_cache_keys_are_shared_per_project_and_model_and_keep_the_session_header(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let key = PromptCacheKey::for_project("prj_a", "openai", "gpt-6-luna");
        assert_eq!(key.as_str().len(), MAX_PROMPT_CACHE_KEY_BYTES);
        assert!(key.as_str().bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(
            key,
            PromptCacheKey::for_project("prj_a", "openai", "gpt-6-luna")
        );
        for other in [
            PromptCacheKey::for_project("prj_b", "openai", "gpt-6-luna"),
            PromptCacheKey::for_project("prj_a", "anthropic", "gpt-6-luna"),
            PromptCacheKey::for_project("prj_a", "openai", "gpt-6-terra"),
        ] {
            assert_ne!(key.as_str(), other.as_str());
        }
        // The header follows the key unless a Session value is attached.
        assert_eq!(key.session_header(), key.as_str());
        let session = PromptCacheKey::for_session(&"ses_header".parse()?)?;
        let split = key.clone().with_session_header(&session);
        assert_eq!(split.as_str(), key.as_str());
        assert_eq!(split.session_header(), session.as_str());
        Ok(())
    }

    #[test]
    fn prompt_cache_keys_are_session_stable_distinct_bounded_and_redacted(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let session: SessionId = "ses_cache_a".parse()?;
        let other: SessionId = "ses_cache_b".parse()?;
        let key = PromptCacheKey::for_session(&session)?;
        let same = PromptCacheKey::for_session(&session)?;
        let other = PromptCacheKey::for_session(&other)?;

        assert_eq!(key, same);
        assert_ne!(key, other);
        assert_eq!(key.as_str(), "ses_cache_a");
        assert_eq!(format!("{key:?}"), "PromptCacheKey([REDACTED])");
        Ok(())
    }

    #[test]
    fn oracle_sha_session_keys_shed_the_prefix_and_first_over_bound_refuses(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let suffix = "a".repeat(MAX_PROMPT_CACHE_KEY_BYTES);
        let oracle: SessionId = format!("ses_{suffix}").parse()?;
        assert_eq!(PromptCacheKey::for_session(&oracle)?.as_str(), suffix);

        let imported: SessionId =
            format!("ses_{}", "z".repeat(MAX_PROMPT_CACHE_KEY_BYTES)).parse()?;
        assert_eq!(
            PromptCacheKey::for_session(&imported),
            Err(PromptCacheKeyError {
                bytes: MAX_PROMPT_CACHE_KEY_BYTES + "ses_".len()
            })
        );
        assert_eq!(
            PromptCacheKey::try_new(String::new()),
            Err(PromptCacheKeyError { bytes: 0 })
        );
        Ok(())
    }

    #[test]
    fn codex_tool_text_refuses_the_first_byte_over_its_bound() {
        assert!(CodexToolText::try_new("x".repeat(MAX_CODEX_TOOL_TEXT_BYTES)).is_ok());
        assert_eq!(
            CodexToolText::try_new("x".repeat(MAX_CODEX_TOOL_TEXT_BYTES + 1)),
            Err(CodexToolTextTooLarge {
                bytes: MAX_CODEX_TOOL_TEXT_BYTES + 1
            })
        );
    }

    #[test]
    fn anthropic_requires_a_token_bound_and_owns_thinking() {
        let max_tokens = match MaxOutputTokens::new(8192) {
            Some(value) => value,
            None => panic!("8192 is a valid bound"),
        };
        let request = ProviderRequest::AnthropicMessages(AnthropicMessagesRequest {
            web_search: None,
            uncached_system_suffix: None,
            effort: crate::EffortPolicy::default(),
            model: model("anthropic", "claude-opus-5"),
            messages: hello().into_iter().map(Into::into).collect(),
            // Not an Option — the Messages API rejects a request without it.
            max_tokens,
            instruction_mode: crate::AnthropicInstructionMode::CurrentPrefix,
            thinking: Some(ThinkingConfig::Enabled {
                budget_tokens: 2048,
            }),
            prompt_cache: AnthropicPromptCache::Off,
            tools: Vec::new(),
            tool_choice: Some(ToolChoice::Auto),
        });
        assert_eq!(request.family(), ProtocolFamily::AnthropicMessages);
    }

    #[test]
    fn every_family_is_reachable_and_distinct() {
        let families = [
            ProviderRequest::OpenAiResponses(OpenAiResponsesRequest {
                model: model("openai", "gpt-5"),
                input: hello().into_iter().map(Into::into).collect(),
                prompt_cache_key: None,
                max_output_tokens: None,
                tools: Vec::new(),
                web_search: None,
                tool_choice: None,
            })
            .family(),
            ProviderRequest::ChatGptCodex(ChatGptCodexRequest {
                model: model("openai", "gpt-5-codex"),
                input: hello().into_iter().map(Into::into).collect(),
                prompt_cache_key: None,
                tools: Vec::new(),
                web_search: None,
                tool_choice: None,
                reasoning: Default::default(),
                turn: Default::default(),
            })
            .family(),
        ];
        assert_ne!(
            families[0], families[1],
            "the two OpenAI-shaped routes must not collapse into one family"
        );
    }
}
