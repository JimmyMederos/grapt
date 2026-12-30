//! Bounded adapter replay, bound to the exact durable generating selection.
use crate::fragment::{AdapterState, AttemptFragment};
use crate::protocol::ProtocolFamily;
use grapt_types::{EventSeq, ModelId, ModelRef, ModelVariantId, ProviderId, ToolCallId};

mod restore_error;
pub use restore_error::{CompactionBound, CompactionOversize, ReplayError};
mod anthropic;
pub(crate) mod bedrock;
pub(crate) mod gemini;
pub(crate) use anthropic::{
    anthropic_search_state, anthropic_text_state, MAX_SEARCH_BYTES as MAX_ANTHROPIC_SEARCH_BYTES,
};
mod binding;
pub(crate) use binding::{ReplayBinding, ReplayCoordinates};

#[derive(Clone, PartialEq, Eq)]
enum ReplayPayload {
    BedrockThinking(bedrock::Thinking),
    GeminiPart(serde_json::Value),
    NativeSearch(crate::native_search::SearchHistoryItem),
    AnthropicSearch(anthropic::Search),
    AnthropicText(anthropic::Text),
    Signed {
        thinking: String,
        signature: String,
    },
    Redacted {
        data: String,
    },
    /// A Responses `reasoning` output item, reduced to the fields the route
    /// accepts back as input: `type`, `id`, `summary` and the opaque
    /// `encrypted_content`, with the length of that serialized form.
    ResponsesReasoning {
        item: serde_json::Value,
        bytes: usize,
    },
    /// A Responses `compaction` output item (`type`, `id` and the opaque
    /// `encrypted_content`), with the length of that serialized form.
    ResponsesCompaction {
        item: serde_json::Value,
        bytes: usize,
    },
}

/// The most a provider compaction may serialize to, whether in one item or
/// several. Its readers bound more: the retained state at
/// [`AdapterState::MAX_BYTES`], the persisted envelope at its framing beyond
/// this, and the request at the history read bound.
pub const MAX_COMPACTION_ITEM_BYTES: usize = 256 * 1024;
/// Why a provider compaction item was not retained, for the fallback record.
pub const COMPACTION_MALFORMED: &str = "provider compaction item is malformed";

/// The most one replayed Responses reasoning item may serialize to, as the
/// request carries it.
pub const MAX_REASONING_ITEM_BYTES: usize = 64 * 1024;

/// The coordinates a provider compaction item is bound to, taken from the
/// selected target: [`ProviderReplay::redeemable_for`] compares against them.
#[derive(Clone, PartialEq, Eq)]
pub struct CompactionTarget {
    model: ModelRef,
    route: grapt_types::ModelRouteId,
    account: grapt_types::AccountId,
    credential: grapt_types::CredentialVersion,
    family: ProtocolFamily,
    effort: crate::EffortPolicy,
    endpoint: Option<crate::ProviderEndpoint>,
}

impl CompactionTarget {
    /// Where attempts on this target are sent, which reasoning is bound to.
    pub fn with_endpoint(mut self, endpoint: Option<crate::ProviderEndpoint>) -> Self {
        self.endpoint = endpoint;
        self
    }
    /// The binding a Responses reasoning item needs to be sent on this target.
    /// `None` without an endpoint, or where no reasoning item can be sent.
    pub fn reasoning_binding(&self) -> Option<[u8; 32]> {
        let binding = ReplayBinding::for_reasoning(&ReplayCoordinates {
            family: self.family,
            endpoint: self.endpoint.as_ref()?,
            account: &self.account,
            credential: &self.credential,
        })?;
        Some(*binding.bytes())
    }
    /// Request-only generation compatibility. Does not change the target's
    /// provider, model, route, account or credential binding.
    pub fn with_effort_policy(mut self, effort: crate::EffortPolicy) -> Self {
        self.effort = effort;
        self
    }
    pub fn effort_policy(&self) -> crate::EffortPolicy {
        self.effort
    }
    pub fn model(&self) -> &ModelRef {
        &self.model
    }
    pub fn family(&self) -> ProtocolFamily {
        self.family
    }

    pub fn of(target: &grapt_types::ResolvedModelTarget, family: ProtocolFamily) -> Self {
        Self {
            model: target.model_ref().clone(),
            route: target.route().clone(),
            account: target.account().clone(),
            credential: target.credential_version().clone(),
            family,
            effort: crate::EffortPolicy::default(),
            endpoint: None,
        }
    }
}

impl std::fmt::Debug for CompactionTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CompactionTarget([REDACTED])")
    }
}

/// The tokens `bytes` of opaque replay ([`ProviderReplay::opaque_len`]) are
/// taken to cost where no confirmed count includes them. It is base64, three
/// bytes to four characters, of text at about four bytes a token.
pub fn opaque_tokens(bytes: u64) -> u64 {
    let tokens = (u128::from(bytes) * 3).div_ceil(16);
    u64::try_from(tokens).unwrap_or(bytes)
}

/// Closed adapter replay. Canonical history stores opaque artifact bytes;
/// signatures are never prose or portable across selected targets.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderReplay {
    provider: ProviderId,
    model: ModelId,
    variant: Option<ModelVariantId>,
    payload: ReplayPayload,
    instruction_epochs: bool,
    binding: ReplayBinding,
}

impl std::fmt::Debug for ProviderReplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProviderReplay([REDACTED])")
    }
}

impl ProviderReplay {
    pub fn restore(
        provider: ProviderId,
        model: ModelId,
        variant: Option<ModelVariantId>,
        bytes: &str,
    ) -> Result<Self, ReplayError> {
        if bytes.len() > AdapterState::MAX_BYTES {
            return Err("provider replay exceeds its byte bound".into());
        }
        let value: serde_json::Value =
            serde_json::from_str(bytes).map_err(|_| "provider replay artifact is malformed")?;
        let object = value
            .as_object()
            .ok_or("provider replay is not an object")?;
        let payload = match value["kind"].as_str() {
            Some("bedrock-reasoning-v1") if object.len() == 3 => {
                ReplayPayload::BedrockThinking(bedrock::Thinking::restore(&value["item"])?)
            }
            Some("anthropic-thinking-v1" | "anthropic-thinking-v2") if object.len() == 4 => {
                let signature = value["signature"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .ok_or("provider replay signature is missing")?;
                ReplayPayload::Signed {
                    thinking: value["thinking"]
                        .as_str()
                        .ok_or("provider replay thinking is missing")?
                        .into(),
                    signature: signature.into(),
                }
            }
            Some("anthropic-redacted-thinking-v1" | "anthropic-redacted-thinking-v2")
                if object.len() == 3 =>
            {
                ReplayPayload::Redacted {
                    data: value["data"]
                        .as_str()
                        .filter(|text| !text.is_empty())
                        .ok_or("redacted thinking payload is missing")?
                        .into(),
                }
            }
            Some("openai-reasoning-v1") if object.len() == 3 => {
                let (item, bytes) = reasoning_item(&value["item"])
                    .ok_or("provider replay reasoning item is malformed")?;
                ReplayPayload::ResponsesReasoning { item, bytes }
            }
            Some("openai-compaction-v1")
                if object.len() == 3 || object.contains_key("rejected") =>
            {
                compaction_payload(&value)?
            }
            Some("openai-web-search-v1") if object.len() == 3 => ReplayPayload::NativeSearch(
                crate::native_search::SearchHistoryItem::from_output(&value["item"])
                    .map_err(|_| "native web search replay is malformed")?,
            ),
            Some("anthropic-web-search-v1") if object.len() == 3 => {
                let pair = value["item"]
                    .as_array()
                    .filter(|pair| pair.len() == 2)
                    .ok_or("Anthropic search replay is not a pair")?;
                ReplayPayload::AnthropicSearch(anthropic::Search::restore(&pair[0], &pair[1])?)
            }
            Some("anthropic-text-v1") if object.len() == 4 => {
                ReplayPayload::AnthropicText(anthropic::Text::restore(
                    &value["item"],
                    value["rendered"]
                        .as_str()
                        .ok_or("Anthropic rendered text is missing")?,
                )?)
            }
            Some("gemini-part-v1") if object.len() == 3 => {
                ReplayPayload::GeminiPart(gemini::part(&value["item"])?)
            }
            _ => return Err("provider replay format is unsupported".into()),
        };
        let encoded = value["binding"]
            .as_array()
            .filter(|bytes| bytes.len() == 32)
            .ok_or("provider replay binding is missing")?;
        let mut binding = [0u8; 32];
        for (index, byte) in encoded.iter().enumerate() {
            binding[index] = byte
                .as_u64()
                .and_then(|value| u8::try_from(value).ok())
                .ok_or("provider replay binding is malformed")?;
        }
        Ok(Self {
            provider,
            model,
            variant,
            payload,
            instruction_epochs: matches!(
                value["kind"].as_str(),
                Some("anthropic-thinking-v2" | "anthropic-redacted-thinking-v2")
            ),
            binding: ReplayBinding(binding),
        })
    }
    /// Old native signed state must retain the prefix representation that produced it.
    pub fn requires_legacy_anthropic_prefix(&self) -> bool {
        !self.instruction_epochs && self.is_anthropic_thinking()
    }
    /// Thinking signatures require the exact conversation prefix that produced
    /// them. A fork can retain conversation text without retaining this state.
    pub fn is_anthropic_thinking(&self) -> bool {
        matches!(
            self.payload,
            ReplayPayload::Signed { .. } | ReplayPayload::Redacted { .. }
        )
    }
    /// Whether this item shows the reader nothing and calls no tool: thinking,
    /// reasoning, or a Gemini part carrying only a thought or its signature.
    pub fn is_reasoning(&self) -> bool {
        match &self.payload {
            ReplayPayload::BedrockThinking(_)
            | ReplayPayload::Signed { .. }
            | ReplayPayload::Redacted { .. }
            | ReplayPayload::ResponsesReasoning { .. } => true,
            ReplayPayload::GeminiPart(part) => {
                part["thought"] == true
                    || (part.get("functionCall").is_none()
                        && part["text"].as_str().is_none_or(str::is_empty))
            }
            ReplayPayload::NativeSearch(_)
            | ReplayPayload::AnthropicSearch(_)
            | ReplayPayload::AnthropicText(_)
            | ReplayPayload::ResponsesCompaction { .. } => false,
        }
    }
    /// How many of [`Self::byte_len`] are state only its provider reads:
    /// encrypted content, a signature or a redacted block. A tokenizer never
    /// sees them as text, so they say little about tokens ([`opaque_tokens`]).
    /// Thinking and summaries beside them are plain text and are not counted.
    pub fn opaque_len(&self) -> usize {
        match &self.payload {
            ReplayPayload::BedrockThinking(thinking) => thinking.opaque_len(),
            ReplayPayload::Signed { signature, .. } => signature.len(),
            ReplayPayload::Redacted { data } => data.len(),
            ReplayPayload::ResponsesReasoning { item, .. }
            | ReplayPayload::ResponsesCompaction { item, .. } => {
                item["encrypted_content"].as_str().map_or(0, str::len)
            }
            ReplayPayload::GeminiPart(_)
            | ReplayPayload::NativeSearch(_)
            | ReplayPayload::AnthropicSearch(_)
            | ReplayPayload::AnthropicText(_) => 0,
        }
    }
    pub fn is_bedrock_thinking(&self) -> bool {
        matches!(self.payload, ReplayPayload::BedrockThinking(_))
    }
    pub(crate) fn bedrock_block(&self) -> Option<serde_json::Value> {
        match &self.payload {
            ReplayPayload::BedrockThinking(thinking) => Some(thinking.block()),
            _ => None,
        }
    }
    pub fn is_anthropic_search(&self) -> bool {
        matches!(self.payload, ReplayPayload::AnthropicSearch(_))
    }
    pub fn is_gemini(&self) -> bool {
        matches!(self.payload, ReplayPayload::GeminiPart(_))
    }
    /// True when this native replay carries a Gemini `functionCall` part that
    /// `gemini::input` reconciles against the typed tool call.
    pub fn is_gemini_function_call(&self) -> bool {
        self.gemini_part()
            .is_some_and(|part| part.get("functionCall").is_some())
    }
    pub(crate) fn gemini_part(&self) -> Option<&serde_json::Value> {
        match &self.payload {
            ReplayPayload::GeminiPart(part) => Some(part),
            _ => None,
        }
    }
    /// Recover the durable ID of an older Gemini call from its captured Tool item.
    pub fn reconcile_gemini_call(
        &mut self,
        captured: Option<&ToolCallId>,
    ) -> Result<(), &'static str> {
        if let ReplayPayload::GeminiPart(part) = &mut self.payload {
            if let Some(id) = part.pointer_mut("/functionCall/id") {
                let call = captured.ok_or("Gemini call replay has no adjacent captured call")?;
                *id = call.as_str().into();
            }
        }
        Ok(())
    }

    pub fn gemini_rendered_text(&self) -> Option<&str> {
        self.gemini_part()
            .filter(|part| part["thought"] != true)?
            .get("text")?
            .as_str()
    }
    pub fn is_anthropic_text(&self) -> bool {
        matches!(self.payload, ReplayPayload::AnthropicText(_))
    }
    /// Exact visible text captured atomically beside the native text block.
    pub fn anthropic_rendered_text(&self) -> Option<&str> {
        match &self.payload {
            ReplayPayload::AnthropicText(text) => Some(&text.rendered),
            _ => None,
        }
    }

    /// Thinking is signed over the conversation prefix that produced it.
    /// Rebuilding that prefix invalidates earlier blocks, while later blocks
    /// can still carry the current tool-use exchange.
    pub fn can_replay_after_prefix_rewrite(
        &self,
        produced_at: EventSeq,
        rewritten_at: Option<EventSeq>,
    ) -> bool {
        !(self.is_anthropic_thinking() || self.is_bedrock_thinking())
            || rewritten_at.is_none_or(|rewrite| produced_at > rewrite)
    }

    /// Replay eligibility when compaction preserves a contiguous leading prefix
    /// `[0..preserved_prefix_until)` verbatim. Blocks inside that preserved
    /// prefix retain their exact preceding bytes and remain replayable.
    pub fn can_replay_after_prefix_rewrite_preserving(
        &self,
        produced_at: EventSeq,
        rewritten_at: Option<EventSeq>,
        preserved_prefix_until: Option<EventSeq>,
    ) -> bool {
        if preserved_prefix_until.is_some_and(|until| produced_at < until) {
            return true;
        }
        self.can_replay_after_prefix_rewrite(produced_at, rewritten_at)
    }
    pub fn matches(&self, model: &ModelRef) -> bool {
        &self.provider == model.provider()
            && &self.model == model.model()
            && self.variant.as_ref() == model.variant()
    }
    pub(crate) fn matches_effort(&self, model: &ModelRef, effort: crate::EffortPolicy) -> bool {
        &self.provider == model.provider()
            && &self.model == model.model()
            && effort.variants_match(self.variant.as_ref(), model.variant())
    }
    /// Compacted context can retain generation overrides. A changed effort
    /// needs chronological support and a known value to reassert after it.
    pub(crate) fn matches_compaction(&self, model: &ModelRef, effort: crate::EffortPolicy) -> bool {
        self.matches(model)
            || (effort.updates()
                && effort.resolve(model.variant()).is_some()
                && self.matches_effort(model, effort))
    }
    pub fn byte_len(&self) -> usize {
        match &self.payload {
            ReplayPayload::BedrockThinking(thinking) => thinking.bytes(),
            ReplayPayload::NativeSearch(item) => item.byte_len(),
            ReplayPayload::GeminiPart(part) => part.to_string().len(),
            ReplayPayload::AnthropicSearch(search) => search.bytes,
            ReplayPayload::AnthropicText(text) => text.bytes,
            ReplayPayload::Signed {
                thinking,
                signature,
            } => thinking.len().saturating_add(signature.len()),
            ReplayPayload::Redacted { data } => data.len(),
            ReplayPayload::ResponsesReasoning { bytes, .. }
            | ReplayPayload::ResponsesCompaction { bytes, .. } => *bytes,
        }
    }
    /// The already-executed native call represented by this history item.
    pub fn native_search_call(&self) -> Option<&grapt_types::ToolCallId> {
        match &self.payload {
            ReplayPayload::NativeSearch(item) => Some(item.call()),
            ReplayPayload::AnthropicSearch(search) => Some(&search.call),
            _ => None,
        }
    }

    pub(crate) fn native_search_item(&self) -> Option<&crate::native_search::SearchHistoryItem> {
        match &self.payload {
            ReplayPayload::NativeSearch(item) => Some(item),
            _ => None,
        }
    }

    /// Whether this replays a Responses compaction item.
    pub fn is_responses_compaction(&self) -> bool {
        matches!(self.payload, ReplayPayload::ResponsesCompaction { .. })
    }
    /// Whether this compaction item may be sent to `target` over `family`:
    /// the same provider and model, an equal variant or a recognized effort
    /// selection under explicit generation policy, and the same family, route,
    /// account and credential version that produced it. Anything else is
    /// recovered from durable history rather than sent.
    pub fn redeemable_for(&self, target: &CompactionTarget) -> bool {
        self.is_responses_compaction()
            && self.matches_compaction(&target.model, target.effort)
            && ReplayBinding::compaction_parts(
                target.family,
                &target.route,
                &target.account,
                &target.credential,
            )
            .is_some_and(|binding| self.binding == binding)
    }
    /// Whether this replays a Responses reasoning item rather than Anthropic
    /// thinking.
    pub fn is_responses_reasoning(&self) -> bool {
        matches!(self.payload, ReplayPayload::ResponsesReasoning { .. })
    }
    /// Whether send keeps this reasoning item in a request to `target`: to the
    /// model that produced it, at an effort the target's policy lets it follow,
    /// over the same protocol, endpoint, route, account and credential. A
    /// target whose endpoint is unknown is judged by its protocol instead.
    pub fn reasoning_replays_to(&self, target: &CompactionTarget) -> bool {
        self.is_responses_reasoning()
            && self.matches_effort(&target.model, target.effort)
            && match target.endpoint {
                Some(_) => target.reasoning_binding() == Some(self.binding.0),
                None => matches!(
                    target.family,
                    ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex
                ),
            }
    }
    pub(crate) fn responses_item(&self) -> Option<&serde_json::Value> {
        match &self.payload {
            ReplayPayload::ResponsesReasoning { item, .. }
            | ReplayPayload::ResponsesCompaction { item, .. } => Some(item),
            ReplayPayload::NativeSearch(item) => Some(item.item()),
            ReplayPayload::BedrockThinking(_)
            | ReplayPayload::Signed { .. }
            | ReplayPayload::GeminiPart(_)
            | ReplayPayload::Redacted { .. }
            | ReplayPayload::AnthropicSearch(_)
            | ReplayPayload::AnthropicText(_) => None,
        }
    }
    /// Every byte this replay carries, as length-prefixed fields, for
    /// [`crate::request::prefix_digest`].
    pub(crate) fn digest_fields(&self, field: &mut impl FnMut(&[u8])) {
        if self.instruction_epochs {
            field(b"anthropic-instruction-epochs-v1");
        }
        field(self.provider.as_str().as_bytes());
        field(self.model.as_str().as_bytes());
        field(
            self.variant
                .as_ref()
                .map_or(&[][..], |variant| variant.as_str().as_bytes()),
        );
        field(&self.binding.0);
        match &self.payload {
            ReplayPayload::BedrockThinking(thinking) => thinking.digest(field),
            ReplayPayload::GeminiPart(part) => {
                field(b"gemini-part-v1");
                field(part.to_string().as_bytes());
            }
            ReplayPayload::AnthropicSearch(search) => {
                field(b"anthropic-web-search-v1");
                field(search.item.to_string().as_bytes());
            }
            ReplayPayload::AnthropicText(text) => {
                field(b"anthropic-text-v1");
                field(text.item.to_string().as_bytes());
                field(text.rendered.as_bytes());
            }
            ReplayPayload::NativeSearch(item) => {
                field(b"native-web-search");
                field(item.item().to_string().as_bytes());
            }
            ReplayPayload::Signed {
                thinking,
                signature,
            } => {
                field(b"signed");
                field(thinking.as_bytes());
                field(signature.as_bytes());
            }
            ReplayPayload::Redacted { data } => {
                field(b"redacted");
                field(data.as_bytes());
            }
            ReplayPayload::ResponsesReasoning { item, .. } => {
                field(b"reasoning");
                field(item.to_string().as_bytes());
            }
            ReplayPayload::ResponsesCompaction { item, .. } => {
                field(b"compaction");
                field(item.to_string().as_bytes());
            }
        }
    }
    pub(crate) fn bound_to(&self, binding: &ReplayBinding) -> bool {
        &self.binding == binding
    }
    pub(crate) fn anthropic_block(&self) -> Option<serde_json::Value> {
        match &self.payload {
            ReplayPayload::AnthropicSearch(search) => Some(search.item.clone()),
            ReplayPayload::AnthropicText(text) => Some(text.item.clone()),
            ReplayPayload::Signed {
                thinking,
                signature,
            } => Some(
                serde_json::json!({"type":"thinking", "thinking":thinking, "signature":signature}),
            ),
            ReplayPayload::Redacted { data } => {
                Some(serde_json::json!({"type":"redacted_thinking", "data":data}))
            }
            ReplayPayload::BedrockThinking(_)
            | ReplayPayload::NativeSearch(_)
            | ReplayPayload::GeminiPart(_)
            | ReplayPayload::ResponsesReasoning { .. }
            | ReplayPayload::ResponsesCompaction { .. } => None,
        }
    }
}

pub(crate) fn thinking_state(
    thinking: String,
    signature: String,
    binding: &ReplayBinding,
    mode: crate::AnthropicInstructionMode,
) -> Result<AdapterState, &'static str> {
    let kind = match mode {
        crate::AnthropicInstructionMode::CurrentPrefix
        | crate::AnthropicInstructionMode::SystemPrefix => "anthropic-thinking-v1",
        crate::AnthropicInstructionMode::Epochs => "anthropic-thinking-v2",
    };
    let bytes = serde_json::json!({"kind":kind, "thinking":thinking,"signature":signature,"binding":binding.0}).to_string();
    AdapterState::retain(bytes).map_err(|_| "thinking replay exceeds its byte bound")
}

pub(crate) fn redacted_state(
    data: String,
    binding: &ReplayBinding,
    mode: crate::AnthropicInstructionMode,
) -> Result<AdapterState, &'static str> {
    let kind = match mode {
        crate::AnthropicInstructionMode::CurrentPrefix
        | crate::AnthropicInstructionMode::SystemPrefix => "anthropic-redacted-thinking-v1",
        crate::AnthropicInstructionMode::Epochs => "anthropic-redacted-thinking-v2",
    };
    let bytes = serde_json::json!({"kind":kind,"data":data,"binding":binding.0}).to_string();
    AdapterState::retain(bytes).map_err(|_| "redacted thinking exceeds its replay bound")
}

/// The replay state of a Responses `reasoning` output item, or `None` when it
/// carries no encrypted content, is malformed, or exceeds
/// [`MAX_REASONING_ITEM_BYTES`]. Such an item is not replayed; the turn goes on.
pub(crate) fn reasoning_state(
    item: &serde_json::Value,
    binding: &ReplayBinding,
) -> Option<AdapterState> {
    let (item, _) = reasoning_item(item)?;
    let bytes = serde_json::json!({"kind":"openai-reasoning-v1","item":item,"binding":binding.0})
        .to_string();
    AdapterState::retain(bytes).ok()
}

/// The fields of a reasoning item the Responses route takes back as input, and
/// their serialized length, when they are well formed and serialize within
/// [`MAX_REASONING_ITEM_BYTES`]. The stream's frame bound already caps the
/// item read here at [`AdapterState::MAX_BYTES`].
fn reasoning_item(item: &serde_json::Value) -> Option<(serde_json::Value, usize)> {
    if item["type"].as_str() != Some("reasoning") {
        return None;
    }
    let id = item["id"].as_str().filter(|id| !id.is_empty())?;
    let encrypted = item["encrypted_content"]
        .as_str()
        .filter(|content| !content.is_empty())?;
    let summary = item["summary"]
        .as_array()?
        .iter()
        .map(|part| {
            (part["type"].as_str() == Some("summary_text"))
                .then(|| part["text"].as_str())
                .flatten()
                .map(|text| serde_json::json!({"type":"summary_text","text":text}))
        })
        .collect::<Option<Vec<_>>>()?;
    let item = serde_json::json!({
        "type": "reasoning",
        "id": id,
        "summary": summary,
        "encrypted_content": encrypted,
    });
    // Counted as serialized: empty summary parts still cost request bytes.
    let bytes = item.to_string().len();
    (bytes <= MAX_REASONING_ITEM_BYTES).then_some((item, bytes))
}

/// The replay state of a Responses `compaction` output item. Always produced,
/// so a compaction call can tell a missing item from a rejected one: an item
/// too large to retain becomes a marker that restores as
/// [`CompactionBound::State`] with the size it had.
pub(crate) fn compaction_state(item: &serde_json::Value, binding: &ReplayBinding) -> AdapterState {
    let bytes = serde_json::json!({"kind":"openai-compaction-v1","item":item,"binding":binding.0})
        .to_string();
    AdapterState::retain(bytes).unwrap_or_else(|refused| {
        AdapterState::retain(
            serde_json::json!({"kind":"openai-compaction-v1","rejected":"oversize",
                "bytes":refused.bytes,"binding":binding.0})
            .to_string(),
        )
        .unwrap_or_else(|_| AdapterState::none())
    })
}

/// A retained compaction state bound to `target`, as a compaction call would
/// retain it there. For product journeys that commit a provider compaction
/// without a live route.
#[cfg(any(test, feature = "loopback-testkit", feature = "deterministic-testkit"))]
pub fn compaction_fixture_state(item: &serde_json::Value, target: &CompactionTarget) -> String {
    let binding = ReplayBinding::compaction_parts(
        target.family,
        &target.route,
        &target.account,
        &target.credential,
    )
    .unwrap_or(ReplayBinding([0; 32]));
    serde_json::json!({"kind":"openai-compaction-v1","item":item,"binding":binding.0}).to_string()
}

/// A retained compaction state, or the size a rejected one had.
fn compaction_payload(value: &serde_json::Value) -> Result<ReplayPayload, ReplayError> {
    if value.get("rejected").is_none() {
        let (item, bytes) = compaction_item(&value["item"])?;
        return Ok(ReplayPayload::ResponsesCompaction { item, bytes });
    }
    let bytes = value["bytes"].as_u64().map(usize::try_from);
    let Some(Ok(bytes)) = bytes else {
        return Err(COMPACTION_MALFORMED.into());
    };
    Err(CompactionOversize {
        bound: CompactionBound::State,
        measured: bytes,
        limit: AdapterState::MAX_BYTES,
    }
    .into())
}

/// The fields of a compaction item the route takes back as input, and their
/// serialized length, within [`MAX_COMPACTION_ITEM_BYTES`].
fn compaction_item(item: &serde_json::Value) -> Result<(serde_json::Value, usize), ReplayError> {
    if item["type"].as_str() != Some("compaction") {
        return Err(COMPACTION_MALFORMED.into());
    }
    let id = item["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(COMPACTION_MALFORMED)?;
    let encrypted = item["encrypted_content"]
        .as_str()
        .filter(|content| !content.is_empty())
        .ok_or(COMPACTION_MALFORMED)?;
    let item = serde_json::json!({"type": "compaction", "id": id, "encrypted_content": encrypted});
    let bytes = item.to_string().len();
    CompactionOversize::check(CompactionBound::Item, bytes, MAX_COMPACTION_ITEM_BYTES)?;
    Ok((item, bytes))
}

#[cfg(test)]
#[path = "replay_tests.rs"]
mod tests;

/// Assign a durable identity to the call and its adapter replay together.
pub fn replace_tool_call(
    fragment: &mut AttemptFragment,
    replacement: ToolCallId,
) -> Result<(), &'static str> {
    let (call, state) = match fragment {
        AttemptFragment::ToolInputOpened { call, state, .. }
        | AttemptFragment::ToolInputClosed { call, state, .. }
        | AttemptFragment::ToolCalled { call, state, .. }
        | AttemptFragment::HostedToolResult { call, state, .. }
        | AttemptFragment::HostedToolFailed { call, state, .. } => (call, Some(state)),
        AttemptFragment::ToolInputDelta { call, .. }
        | AttemptFragment::ToolInputInvalid { call, .. } => (call, None),
        _ => return Err("fragment has no tool call identity"),
    };
    if *call != replacement {
        if let Some(state) = state {
            replace_call(state, call, &replacement)?;
        }
        *call = replacement;
    }
    Ok(())
}

/// Rewrite only identity fields in the replay envelopes owned by the adapters.
fn replace_call(
    state: &mut AdapterState,
    original: &grapt_types::ToolCallId,
    replacement: &grapt_types::ToolCallId,
) -> Result<(), &'static str> {
    let Some(mut replay) = state
        .capture_bytes()
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(raw).ok())
    else {
        return Ok(());
    };
    let paths: &[&str] = match replay["kind"].as_str() {
        Some("gemini-part-v1") => &["/item/functionCall/id"],
        Some("openai-web-search-v1") => &["/item/id"],
        Some("anthropic-web-search-v1") => &["/item/0/id", "/item/1/tool_use_id"],
        _ => return Ok(()),
    };
    for path in paths {
        let identity = replay
            .pointer_mut(path)
            .filter(|identity| identity.as_str() == Some(original.as_str()))
            .ok_or("adapter replay disagrees with the tool call identity")?;
        *identity = replacement.as_str().into();
    }
    *state = AdapterState::retain(replay.to_string())
        .map_err(|_| "renamed tool call replay exceeds its byte bound")?;
    Ok(())
}

/// Native history stays opaque until it reaches its generating adapter again.
pub(crate) fn search_state(
    item: &crate::native_search::SearchHistoryItem,
    binding: &ReplayBinding,
) -> Result<AdapterState, &'static str> {
    AdapterState::retain(
        serde_json::json!({"kind":"openai-web-search-v1","item":item.item(),"binding":binding.0})
            .to_string(),
    )
    .map_err(|_| "native web search replay exceeds its byte bound")
}
