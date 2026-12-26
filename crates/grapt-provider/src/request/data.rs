//! Closed request data shared by the provider encoders.
use super::cache::PromptCacheKey;
use crate::protocol::{AnthropicInstructionMode, ProtocolFamily};
use grapt_config::policy::ToolName;
use grapt_types::{ModelRef, SessionId, ToolCallId};

/// Maximum UTF-8 bytes accepted in one Codex function-call argument or
/// function-call output item. This matches the runtime's durable tool capture
/// ceiling, so continuation can never widen an already bounded artifact.
pub const MAX_CODEX_TOOL_TEXT_BYTES: usize = 1_024 * 1_024;

/// A positive output-token bound.
///
/// Zero is unrepresentable: a request for zero output tokens is not a
/// meaningful bound, and the oracle's optional number cannot say so.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MaxOutputTokens(u32);

impl MaxOutputTokens {
    pub fn new(value: u32) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(Self(value))
        }
    }

    pub fn value(self) -> u32 {
        self.0
    }
}

/// How the model may use tools. Closed, per route-independent semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named { tool: String },
}

/// Tool input syntax; text tools retain a JSON fallback for function-only routes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolInputFormat {
    #[default]
    Json,
    /// A Lark grammar for provider-native text input. The normalized input is
    /// the JSON object `{ "input": <text> }` on every route.
    Text { grammar: String },
}

/// A tool offered to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDefinition {
    pub input_format: ToolInputFormat,
    pub name: String,
    /// Concise model-facing semantics. `None` omits the field on every wire
    /// family; callers must not encode absence as an empty description.
    pub description: Option<String>,
    /// JSON Schema for the tool input, carried as text. It is opaque to the
    /// runtime and is not a place to smuggle request parameters.
    pub input_schema: String,
}

/// One turn of conversation input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputMessage {
    pub role: MessageRole,
    pub content: String,
}

/// Bounded model-facing text carried by a Codex tool call or output item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexToolText(String);

impl CodexToolText {
    pub fn try_new(value: String) -> Result<Self, CodexToolTextTooLarge> {
        if value.len() > MAX_CODEX_TOOL_TEXT_BYTES {
            return Err(CodexToolTextTooLarge { bytes: value.len() });
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexToolTextTooLarge {
    pub bytes: usize,
}

impl core::fmt::Display for CodexToolTextTooLarge {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            formatter,
            "Codex tool text carries {} bytes, exceeding the {}-byte bound",
            self.bytes, MAX_CODEX_TOOL_TEXT_BYTES
        )
    }
}

impl std::error::Error for CodexToolTextTooLarge {}

/// Closed conversation input shared by the concrete request families.
///
/// These are protocol-neutral typed facts. Provider-shaped JSON exists only
/// in the route adapter that serializes this enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexInputItem {
    /// Request-local boundary of one durable assistant response. Never emitted
    /// as a vendor item; keeps adjacent responses distinct during projection.
    AssistantResponseStart,
    /// Start a new User message after a complete prefix (a fork or summary).
    UserTurnStart,
    /// Trusted, request-local generation selection before its originating input.
    EffortUpdate(crate::ReasoningEffort),
    ProviderReplay(crate::replay::ProviderReplay),
    /// Committed reasoning for an explicitly opted-in compatible endpoint.
    CompatibleReasoning(CodexToolText),
    Message(InputMessage),
    /// User-supplied image content, kept separate from prose and file paths.
    ImageUser {
        text: CodexToolText,
        images: crate::InputImages,
    },
    ToolCall {
        call: ToolCallId,
        tool: ToolName,
        arguments: CodexToolText,
    },
    /// Provider-neutral text tool input, reconstructed from ordinary committed
    /// JSON arguments by the product's tool registry. No vendor event is stored.
    TextToolCall {
        call: ToolCallId,
        tool: ToolName,
        input: CodexToolText,
    },
    ToolOutput {
        call: ToolCallId,
        output: CodexToolText,
        is_error: bool,
    },
    /// A successful image tool result; failures remain ordinary ToolOutput.
    ImageToolOutput {
        call: ToolCallId,
        output: CodexToolText,
        images: crate::InputImages,
    },
    /// Ask an OpenAI Responses route to compact the input before it: the
    /// response carries the provider's opaque compaction item. Only the
    /// Responses families accept it.
    CompactionTrigger,
}

impl From<InputMessage> for CodexInputItem {
    fn from(message: InputMessage) -> Self {
        Self::Message(message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRole {
    System,
    User,
    Assistant,
}

/// Anthropic thinking. Anthropic-only by construction — no other
/// request type in this module has a field of this type.
///
/// Copyright 2023-2026 SpaceXAI.
/// Apache-2.0. Modified by Grapt: no serde dependency, adaptive summary only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingConfig {
    /// Legacy models require a caller-set budget below the output bound.
    Enabled { budget_tokens: u32 },
    /// Adaptive models choose their own budget; expose the supported summary.
    Adaptive,
}

/// Anthropic prompt caching. Anthropic-only by construction, like
/// [`ThinkingConfig`]: the OpenAI routes key their cache by
/// [`PromptCacheKey`] and have no field of this type.
///
/// The adapter owns marker placement. A caller chooses whether the request asks
/// for caching and how long its conversation is kept; it cannot place, count or
/// time-limit individual markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicPromptCache {
    /// No `cache_control` marker is emitted.
    Off,
    /// Mark the stable prefix boundaries — the last tool and the end of the
    /// system instructions — with a one-hour ephemeral lifetime, and rolling
    /// conversation history breakpoints with `conversation`. The prefix is
    /// always one hour, so no longer marker ever follows a shorter one.
    /// Markers are requests for reuse, never evidence of it.
    StablePrefix {
        conversation: grapt_types::PromptCacheTtl,
    },
    /// Same as [`Self::StablePrefix`], plus an explicit conversation
    /// `cache_control` anchor at the end of the preserved warm prefix
    /// (`prefix_items` leading items in `request.messages`) so tails longer
    /// than Anthropic's 20-block lookback still hit the cached warm prefix.
    StablePrefixWithAnchor {
        conversation: grapt_types::PromptCacheTtl,
        prefix_items: usize,
    },
}

/// Prompt-cache markers on the OpenAI-compatible chat route.
///
/// Only Anthropic models behind a compatible gateway (OpenRouter) need explicit
/// breakpoints; other models cache an unchanged prefix implicitly and get
/// none. As with [`AnthropicPromptCache`], the caller chooses whether to ask
/// and the adapter owns placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatiblePromptCache {
    /// No `cache_control` marker is emitted.
    Off,
    /// The oracle's rule (`ProviderTransform` caching): the first two system
    /// messages and the last two other messages that carry text get an
    /// ephemeral `cache_control` on their content, four markers at most.
    AnthropicBreakpoints,
}

/// OpenAI Responses API request.
///
/// This route *does* support `max_output_tokens`, so the field exists here.
/// It has no `thinking` — that is Anthropic's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiResponsesRequest {
    pub model: ModelRef,
    pub input: Vec<CodexInputItem>,
    pub prompt_cache_key: Option<PromptCacheKey>,
    pub max_output_tokens: Option<MaxOutputTokens>,
    pub tools: Vec<ToolDefinition>,
    pub web_search: Option<crate::WebSearchSpec>,
    pub tool_choice: Option<ToolChoice>,
}

/// ChatGPT/Codex backend request.
///
/// Deliberately has **no** `max_output_tokens` field. The Codex backend
/// rejects it, and the oracle's answer was to build it and delete it again
/// (`openai-responses.ts:122`). Here it is unnameable, so the recurring
/// regression cannot be reintroduced without a compile error.
///
/// Compile-fail probe 04 is the counterexample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatGptCodexRequest {
    pub model: ModelRef,
    pub input: Vec<CodexInputItem>,
    pub prompt_cache_key: Option<PromptCacheKey>,
    pub tools: Vec<ToolDefinition>,
    pub web_search: Option<crate::WebSearchSpec>,
    pub tool_choice: Option<ToolChoice>,
    /// What the request asks of the model's reasoning, from the route's
    /// account catalog (see [`CodexReasoning`]).
    pub reasoning: CodexReasoning,
    /// The execution's sticky-routing token (see [`CodexTurn`]).
    pub turn: CodexTurn,
}

/// The ChatGPT/Codex transport's sticky-routing state. The latest valid
/// `x-codex-turn-state` is echoed on later requests that share the handle,
/// account, and model. The opener can share a handle across turns of a Session.
/// The request's own handle also carries independent thread identity. The token
/// is never displayed.
#[derive(Clone, Default)]
pub struct CodexTurn {
    state: std::sync::Arc<
        std::sync::Mutex<Option<(grapt_types::AccountId, grapt_types::ModelId, String)>>,
    >,
    thread: Option<SessionId>,
}

/// The most a sticky-routing token may hold.
const MAX_TURN_STATE_BYTES: usize = 4096;

impl CodexTurn {
    /// A new execution's routing state, bound to its actual durable Session.
    pub fn for_session(session: SessionId) -> Self {
        Self {
            thread: Some(session),
            ..Self::default()
        }
    }

    pub(crate) fn thread_id(&self) -> Option<&str> {
        self.thread.as_ref().map(SessionId::as_str)
    }

    /// Clear any cached sticky-routing token synchronously.
    pub fn clear_sync(&self) {
        if let Ok(mut state) = self.state.lock() {
            *state = None;
        }
    }

    /// Clear any cached sticky-routing token (e.g. after `/rewind` or history truncation).
    pub async fn clear(&self) {
        self.clear_sync();
    }

    /// The token to send for `(account, model)`, once this turn received one for both.
    pub(crate) fn header_for(
        &self,
        account: &grapt_types::AccountId,
        model: &grapt_types::ModelId,
    ) -> Option<String> {
        let state = self.state.try_lock().ok()?;
        state
            .as_ref()
            .filter(|(owner, held_model, _)| owner == account && held_model == model)
            .map(|(_, _, token)| token.clone())
    }

    /// Update routing from a response carrying a bounded, visible-ASCII token.
    pub(crate) async fn capture(
        &self,
        account: &grapt_types::AccountId,
        model: &grapt_types::ModelId,
        token: &str,
    ) {
        if token.is_empty()
            || token.len() > MAX_TURN_STATE_BYTES
            || !token.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            if state.as_ref().is_none_or(|(owner, held_model, held)| {
                owner != account || held_model != model || held != token
            }) {
                *state = Some((account.clone(), model.clone(), token.to_owned()));
            }
        }
    }

    /// Clear only the token the backend rejected. A concurrent response may
    /// already have rotated it.
    pub(crate) async fn reject(
        &self,
        account: &grapt_types::AccountId,
        model: &grapt_types::ModelId,
        sent: &str,
    ) {
        if let Ok(mut state) = self.state.lock() {
            if state.as_ref().is_some_and(|(owner, held_model, held)| {
                owner == account && held_model == model && held == sent
            }) {
                *state = None;
            }
        }
    }
}

/// Routing state never distinguishes one request from another.
impl PartialEq for CodexTurn {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for CodexTurn {}

impl std::fmt::Debug for CodexTurn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CodexTurn([REDACTED])")
    }
}

/// The reasoning a ChatGPT/Codex request asks for, from the account
/// catalog's model capabilities. Constant for a selected
/// model, so a Session's request prefix does not change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CodexReasoning {
    /// Account-advertised chronological effort support and known default.
    pub effort: crate::EffortPolicy,
    /// `use_responses_lite`: keep every turn's reasoning in context
    /// (`reasoning.context: "all_turns"`). The Codex-internal Responses Lite
    /// header is not sent: it requires parallel tool calls off and changes the
    /// rendered prompt.
    pub all_turns: bool,
    /// `supports_reasoning_summary_parameter` (or, where a row omits it,
    /// `supports_reasoning_summaries`): ask for a reasoning summary
    /// (`reasoning.summary: "auto"`), only where the route
    /// accepts the parameter. On the Luna OAuth route only such a
    /// request returns the encrypted reasoning items replay carries back.
    pub summary: bool,
}

/// Anthropic Messages API request.
///
/// `max_tokens` is **required** here, unlike the OpenAI routes' optional
/// bound — the Messages API rejects a request without it. An `Option` would
/// misrepresent the protocol, so the type does not offer one.
///
/// Responses-only cache routing is not an Anthropic request coordinate:
/// ```compile_fail
/// use grapt_provider::{AnthropicMessagesRequest, PromptCacheKey};
/// fn set_responses_cache_key(request: &mut AnthropicMessagesRequest, key: PromptCacheKey) {
///     request.prompt_cache_key = Some(key);
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicMessagesRequest {
    /// Trusted System context placed after the stable system cache boundary.
    /// The product extracts it by typed instruction identity, never text matching.
    pub uncached_system_suffix: Option<String>,
    /// Native effort configuration; unsupported models retain the API default.
    pub effort: crate::EffortPolicy,
    pub model: ModelRef,
    pub messages: Vec<CodexInputItem>,
    pub max_tokens: MaxOutputTokens,
    pub thinking: Option<ThinkingConfig>,
    pub instruction_mode: AnthropicInstructionMode,
    pub prompt_cache: AnthropicPromptCache,
    pub tools: Vec<ToolDefinition>,
    pub web_search: Option<crate::AnthropicWebSearchSpec>,
    pub tool_choice: Option<ToolChoice>,
}

/// An OpenAI-compatible chat-completions request.
///
/// This is the family with the widest membership and the least authority: Grok
/// (`api.x.ai`), gateways, and self-hosted servers all speak it.
///
/// # Why this is a family and not "OpenAI with a different base URL"
///
/// The chat-completions wire shape is genuinely a different protocol from the
/// Responses API — `messages` rather than `input`, `max_tokens` rather than
/// `max_output_tokens`, and `choices[].delta` rather than typed
/// `response.output_text.*` events. Folding it into [`OpenAiResponsesRequest`]
/// with a base-URL swap is the mistake the contract's forbidden "generic body
/// patch" is describing: the two routes would share a field set that neither
/// fully supports.
///
/// It has **no** `thinking` and no `max_output_tokens`: both are other routes'
/// fields, and on this one they are unnameable rather than stripped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiCompatibleRequest {
    pub reasoning_replay: CompatibleReasoningReplay,
    pub model: ModelRef,
    pub messages: Vec<CodexInputItem>,
    /// The chat-completions spelling. Optional, unlike Anthropic's required
    /// bound and unlike the Responses route's differently-named one.
    pub max_tokens: Option<MaxOutputTokens>,
    pub prompt_cache: CompatiblePromptCache,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
    /// The Session this request continues. Never part of the body: the
    /// adapter sends it only as the routing header of a session-routed
    /// gateway that requires one.
    pub routing_session: Option<PromptCacheKey>,
}

/// A compatible endpoint's declared reasoning continuation contract.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CompatibleReasoningReplay {
    #[default]
    None,
    ReasoningContent,
}

/// Native Amazon Bedrock Converse request; auth and endpoints are separate capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BedrockConverseRequest {
    pub model: ModelRef,
    pub messages: Vec<CodexInputItem>,
    pub max_tokens: MaxOutputTokens,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CohereChatRequest {
    pub model: ModelRef,
    pub messages: Vec<CodexInputItem>,
    pub max_tokens: Option<MaxOutputTokens>,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleGeminiRequest {
    pub model: ModelRef,
    pub messages: Vec<CodexInputItem>,
    pub max_tokens: Option<MaxOutputTokens>,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
}

/// The closed provider dispatch. One named protocol family per adapter.
///
/// The session runtime passes one of these — never `serde_json::Value`, a
/// generic body patch, or an `additionalModelRequestFields` equivalent.
///
/// # `Clone` is deliberate, and removing it would not be a seal
///
/// Removing `Clone` cannot stop a borrowed request from becoming an owned
/// duplicate beside a cloned receipt: every concrete per-route request keeps
/// public fields whose types are `Clone` or `Copy`, so anyone holding a borrow
/// rebuilds an identical owned value field by field. What closes that route is
/// not lending the request beside its receipt at all, which is a property of
/// the authority seam. See [`crate::authority`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderRequest {
    GoogleGemini(GoogleGeminiRequest),
    CohereChat(CohereChatRequest),
    VertexGemini(GoogleGeminiRequest),
    OpenAiResponses(OpenAiResponsesRequest),
    ChatGptCodex(ChatGptCodexRequest),
    AnthropicMessages(AnthropicMessagesRequest),
    VertexAnthropic(AnthropicMessagesRequest),
    OpenAiCompatible(OpenAiCompatibleRequest),
    BedrockConverse(BedrockConverseRequest),
    /// IBM native chat uses the same message vocabulary with distinct routing.
    WatsonxChat(OpenAiCompatibleRequest),
}

impl ProviderRequest {
    pub fn family(&self) -> ProtocolFamily {
        match self {
            Self::GoogleGemini(_) => ProtocolFamily::GoogleGemini,
            Self::CohereChat(_) => ProtocolFamily::CohereChat,
            Self::VertexGemini(_) => ProtocolFamily::VertexGemini,
            Self::OpenAiResponses(_) => ProtocolFamily::OpenAiResponses,
            Self::ChatGptCodex(_) => ProtocolFamily::ChatGptCodex,
            Self::AnthropicMessages(_) => ProtocolFamily::AnthropicMessages,
            Self::VertexAnthropic(_) => ProtocolFamily::VertexAnthropic,
            Self::OpenAiCompatible(_) => ProtocolFamily::OpenAiCompatible,
            Self::BedrockConverse(_) => ProtocolFamily::BedrockConverse,
            Self::WatsonxChat(_) => ProtocolFamily::WatsonxChat,
        }
    }

    pub fn model(&self) -> &ModelRef {
        match self {
            Self::CohereChat(request) => &request.model,
            Self::OpenAiResponses(request) => &request.model,
            Self::ChatGptCodex(request) => &request.model,
            Self::AnthropicMessages(request) | Self::VertexAnthropic(request) => &request.model,
            Self::OpenAiCompatible(request) | Self::WatsonxChat(request) => &request.model,
            Self::BedrockConverse(request) => &request.model,
            Self::GoogleGemini(request) | Self::VertexGemini(request) => &request.model,
        }
    }

    /// The conversation this request carries, in order.
    pub fn items(&self) -> &[CodexInputItem] {
        match self {
            Self::OpenAiResponses(request) => &request.input,
            Self::ChatGptCodex(request) => &request.input,
            Self::AnthropicMessages(request) | Self::VertexAnthropic(request) => &request.messages,
            Self::OpenAiCompatible(request) | Self::WatsonxChat(request) => &request.messages,
            Self::BedrockConverse(request) => &request.messages,
            Self::GoogleGemini(request) | Self::VertexGemini(request) => &request.messages,
            Self::CohereChat(request) => &request.messages,
        }
    }

    /// The same conversation, for the boundary that drops foreign replays.
    pub(crate) fn items_mut(&mut self) -> &mut Vec<CodexInputItem> {
        match self {
            Self::OpenAiResponses(request) => &mut request.input,
            Self::ChatGptCodex(request) => &mut request.input,
            Self::AnthropicMessages(request) | Self::VertexAnthropic(request) => {
                &mut request.messages
            }
            Self::OpenAiCompatible(request) | Self::WatsonxChat(request) => &mut request.messages,
            Self::BedrockConverse(request) => &mut request.messages,
            Self::GoogleGemini(request) | Self::VertexGemini(request) => &mut request.messages,
            Self::CohereChat(request) => &mut request.messages,
        }
    }

    /// Native hosted spec, separate from callable function definitions.
    pub fn web_search(&self) -> Option<&crate::WebSearchSpec> {
        match self {
            Self::OpenAiResponses(request) => request.web_search.as_ref(),
            Self::ChatGptCodex(request) => request.web_search.as_ref(),
            Self::AnthropicMessages(_)
            | Self::OpenAiCompatible(_)
            | Self::BedrockConverse(_)
            | Self::GoogleGemini(_)
            | Self::CohereChat(_)
            | Self::VertexAnthropic(_)
            | Self::WatsonxChat(_)
            | Self::VertexGemini(_) => None,
        }
    }

    /// Anthropic's live-only search contract, not the Responses cached/live spec.
    pub fn anthropic_web_search(&self) -> Option<&crate::AnthropicWebSearchSpec> {
        match self {
            Self::AnthropicMessages(request) | Self::VertexAnthropic(request) => {
                request.web_search.as_ref()
            }
            _ => None,
        }
    }

    pub fn tools(&self) -> &[ToolDefinition] {
        match self {
            Self::CohereChat(request) => &request.tools,
            Self::OpenAiResponses(request) => &request.tools,
            Self::ChatGptCodex(request) => &request.tools,
            Self::AnthropicMessages(request) | Self::VertexAnthropic(request) => &request.tools,
            Self::OpenAiCompatible(request) | Self::WatsonxChat(request) => &request.tools,
            Self::BedrockConverse(request) => &request.tools,
            Self::GoogleGemini(request) | Self::VertexGemini(request) => &request.tools,
        }
    }

    pub fn tool_choice(&self) -> Option<&ToolChoice> {
        match self {
            Self::CohereChat(request) => request.tool_choice.as_ref(),
            Self::OpenAiResponses(request) => request.tool_choice.as_ref(),
            Self::ChatGptCodex(request) => request.tool_choice.as_ref(),
            Self::AnthropicMessages(request) | Self::VertexAnthropic(request) => {
                request.tool_choice.as_ref()
            }
            Self::OpenAiCompatible(request) | Self::WatsonxChat(request) => {
                request.tool_choice.as_ref()
            }
            Self::BedrockConverse(request) => request.tool_choice.as_ref(),
            Self::GoogleGemini(request) | Self::VertexGemini(request) => {
                request.tool_choice.as_ref()
            }
        }
    }
}

/// Each concrete request names the model it will be sent for and the tools it
/// offers, so [`crate::authority::ProviderAttemptCarrier`] can refuse one whose
/// model is not the issuance the registry minted, or whose tools the effective
/// graph does not make visible.
///
/// The fields stay public: a caller may build any request it likes, and the
/// carrier is what decides whether it may travel.
macro_rules! targeted_request {
    ($request:ty $(, $native:ident)?) => {
        impl crate::authority::TargetedRequest for $request {
            fn model(&self) -> &ModelRef {
                &self.model
            }

            fn offered_tools(&self) -> Vec<String> {
                let names = self.tools.iter().map(|tool| tool.name.clone());
                $(let names = self.$native.as_ref().map(|_| "web_search".to_owned()).into_iter().chain(names);)?
                names.collect()
            }

            fn tool_choice(&self) -> crate::authority::RequestToolChoice {
                match &self.tool_choice {
                    // `None` and `Auto` both leave the provider free; neither
                    // constrains which tool is called, so neither is a check the
                    // carrier can make.
                    None | Some(ToolChoice::Auto) | Some(ToolChoice::None) => {
                        crate::authority::RequestToolChoice::Unconstrained
                    }
                    Some(ToolChoice::Required) => crate::authority::RequestToolChoice::RequiresSome,
                    Some(ToolChoice::Named { tool }) => {
                        crate::authority::RequestToolChoice::RequiresNamed(tool.clone())
                    }
                }
            }
        }
    };
}

targeted_request!(OpenAiResponsesRequest, web_search);
targeted_request!(ChatGptCodexRequest, web_search);
targeted_request!(AnthropicMessagesRequest, web_search);
targeted_request!(OpenAiCompatibleRequest);
targeted_request!(BedrockConverseRequest);
targeted_request!(GoogleGeminiRequest);
targeted_request!(CohereChatRequest);

/// The dispatch itself is targetable, by delegating to whichever concrete
/// request it carries.
///
/// This is what lets the carrier bind ONE `ProviderRequest` rather than needing
/// a separate generic instantiation per family — and therefore what lets every
/// family travel the same sealed issue/bind/decompose sequence rather than
/// three copies of it.
impl crate::authority::TargetedRequest for ProviderRequest {
    fn model(&self) -> &ModelRef {
        self.model()
    }

    fn offered_tools(&self) -> Vec<String> {
        match self {
            Self::OpenAiResponses(request) => request.offered_tools(),
            Self::ChatGptCodex(request) => request.offered_tools(),
            Self::AnthropicMessages(request) | Self::VertexAnthropic(request) => {
                request.offered_tools()
            }
            Self::OpenAiCompatible(request) | Self::WatsonxChat(request) => request.offered_tools(),
            Self::BedrockConverse(request) => request.offered_tools(),
            Self::GoogleGemini(request) | Self::VertexGemini(request) => request.offered_tools(),
            Self::CohereChat(request) => request.offered_tools(),
        }
    }

    fn tool_choice(&self) -> crate::authority::RequestToolChoice {
        match self.tool_choice() {
            None | Some(ToolChoice::Auto) | Some(ToolChoice::None) => {
                crate::authority::RequestToolChoice::Unconstrained
            }
            Some(ToolChoice::Required) => crate::authority::RequestToolChoice::RequiresSome,
            Some(ToolChoice::Named { tool }) => {
                crate::authority::RequestToolChoice::RequiresNamed(tool.clone())
            }
        }
    }
}
