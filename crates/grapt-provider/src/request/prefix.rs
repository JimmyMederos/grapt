use super::data::{
    CodexInputItem, CompatibleReasoningReplay, MessageRole, ProviderRequest, ThinkingConfig,
    ToolChoice, ToolInputFormat,
};
use crate::effort::{EffortMode, EffortPolicy};
use crate::protocol::{AnthropicInstructionMode, ProtocolFamily};

/// Names the fields below and their order. A stored digest outlives the
/// process that wrote it, so changing either needs another version.
const VERSION: &[u8] = b"grapt/request-prefix/v2";

/// A SHA-256 over `request`'s protocol, model, tools and tool choice, the
/// options that change how its history is rendered, and every byte of its
/// first `items` input items, opaque replay included, so a later request can
/// be checked to repeat this one exactly without retaining it. `None` when the
/// request has fewer items. Not an identity; never displayed.
pub fn prefix_digest(request: &ProviderRequest, items: usize) -> Option<[u8; 32]> {
    use sha2::Digest;
    let items = request.items().get(..items)?;
    let mut hash = sha2::Sha256::new();
    let mut field = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    };
    field(VERSION);
    field(family(request.family()));
    // Not the catalog that issued the model: a later process loads another,
    // and the same prefix must still match there.
    let model = request.model();
    field(model.provider().as_str().as_bytes());
    field(model.model().as_str().as_bytes());
    optional(model.variant().map(|variant| variant.as_str()), &mut field);
    field(&(request.tools().len() as u64).to_be_bytes());
    for tool in request.tools() {
        field(tool.name.as_bytes());
        optional(tool.description.as_deref(), &mut field);
        field(tool.input_schema.as_bytes());
        optional(
            match &tool.input_format {
                ToolInputFormat::Json => None,
                ToolInputFormat::Text { grammar } => Some(grammar),
            },
            &mut field,
        );
    }
    match request.tool_choice() {
        None => field(b"no-tool-choice"),
        Some(ToolChoice::Auto) => field(b"auto"),
        Some(ToolChoice::None) => field(b"none"),
        Some(ToolChoice::Required) => field(b"required"),
        Some(ToolChoice::Named { tool }) => {
            field(b"named");
            field(tool.as_bytes());
        }
    }
    digest_projection(request, &mut field);
    if let Some(search) = request.web_search() {
        field(b"native-web-search");
        field(search.wire().to_string().as_bytes());
    }
    if let Some(search) = request.anthropic_web_search() {
        field(b"anthropic-web-search");
        field(search.wire().to_string().as_bytes());
    }

    if let ProviderRequest::AnthropicMessages(request) | ProviderRequest::VertexAnthropic(request) =
        request
    {
        if let Some(suffix) = request
            .uncached_system_suffix
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            field(b"uncached-system-suffix");
            field(suffix.as_bytes());
        }
    }

    for item in items {
        digest_item(item, &mut field);
    }
    Some(hash.finalize().into())
}

fn optional(value: Option<&str>, field: &mut impl FnMut(&[u8])) {
    field(&[u8::from(value.is_some())]);
    field(value.unwrap_or_default().as_bytes());
}

fn family(family: ProtocolFamily) -> &'static [u8] {
    match family {
        ProtocolFamily::GoogleGemini => b"google-gemini",
        ProtocolFamily::CohereChat => b"cohere-chat",
        ProtocolFamily::VertexGemini => b"vertex-gemini",
        ProtocolFamily::OpenAiResponses => b"openai-responses",
        ProtocolFamily::ChatGptCodex => b"chatgpt-codex",
        ProtocolFamily::AnthropicMessages => b"anthropic-messages",
        ProtocolFamily::VertexAnthropic => b"vertex-anthropic",
        ProtocolFamily::OpenAiCompatible => b"openai-compatible",
        ProtocolFamily::BedrockConverse => b"bedrock-converse",
        ProtocolFamily::WatsonxChat => b"watsonx-chat",
    }
}

/// The options outside the input that decide what the provider renders of it:
/// which turns keep their reasoning, where instructions go and which effort
/// updates are sent. The same items cost another count under another of these.
/// Options that only shape the reply or place cache markers are left out.
fn digest_projection(request: &ProviderRequest, field: &mut impl FnMut(&[u8])) {
    match request {
        ProviderRequest::ChatGptCodex(request) => {
            field(b"all-turns");
            field(&[u8::from(request.reasoning.all_turns)]);
            digest_effort(request.reasoning.effort, field);
        }
        ProviderRequest::AnthropicMessages(request) | ProviderRequest::VertexAnthropic(request) => {
            field(match request.instruction_mode {
                AnthropicInstructionMode::CurrentPrefix => &b"current-prefix"[..],
                AnthropicInstructionMode::Epochs => b"epochs",
                AnthropicInstructionMode::SystemPrefix => b"system-prefix",
            });
            field(match request.thinking {
                None => &b"no-thinking"[..],
                Some(ThinkingConfig::Enabled { .. }) => b"thinking",
                Some(ThinkingConfig::Adaptive) => b"adaptive",
            });
            digest_effort(request.effort, field);
        }
        ProviderRequest::OpenAiCompatible(request) | ProviderRequest::WatsonxChat(request) => {
            field(match request.reasoning_replay {
                CompatibleReasoningReplay::None => &b"no-reasoning-replay"[..],
                CompatibleReasoningReplay::ReasoningContent => b"reasoning-content",
            });
        }
        ProviderRequest::OpenAiResponses(_)
        | ProviderRequest::BedrockConverse(_)
        | ProviderRequest::GoogleGemini(_)
        | ProviderRequest::VertexGemini(_)
        | ProviderRequest::CohereChat(_) => {}
    }
}

fn digest_effort(effort: EffortPolicy, field: &mut impl FnMut(&[u8])) {
    field(match effort.mode {
        EffortMode::Unavailable => &b"effort-unavailable"[..],
        EffortMode::Request => b"effort-request",
        EffortMode::Chronological => b"effort-chronological",
    });
    optional(effort.default.map(|effort| effort.as_str()), field);
}

fn digest_item(item: &CodexInputItem, field: &mut impl FnMut(&[u8])) {
    match item {
        CodexInputItem::EffortUpdate(effort) => {
            field(b"effort");
            field(effort.as_str().as_bytes());
        }
        CodexInputItem::CompatibleReasoning(text) => {
            field(b"compatible-reasoning");
            field(text.as_str().as_bytes());
        }
        CodexInputItem::ProviderReplay(replay) => {
            field(b"replay");
            replay.digest_fields(&mut *field);
        }
        CodexInputItem::Message(message) => {
            field(match message.role {
                MessageRole::System => b"system",
                MessageRole::RuntimeContext => b"runtime-context",
                MessageRole::User => b"user",
                MessageRole::Assistant => b"assistant",
            });
            field(message.content.as_bytes());
        }
        CodexInputItem::ImageUser { text, images } => {
            field(b"image_user");
            field(text.as_str().as_bytes());
            images.digest_fields(&mut *field);
        }
        CodexInputItem::ImageToolOutput {
            call,
            output,
            images,
        } => {
            field(b"image_tool_output");
            field(call.as_str().as_bytes());
            field(output.as_str().as_bytes());
            images.digest_fields(&mut *field);
        }
        CodexInputItem::ToolCall {
            call,
            tool,
            arguments,
        } => {
            field(b"call");
            field(call.as_str().as_bytes());
            field(tool.as_str().as_bytes());
            // Include both the original spelling and the optional projection
            // consumed by object-only routes.
            field(arguments.as_str().as_bytes());
            if let Some(object) = &arguments.recovered_object {
                field(b"recovered-object");
                field(object.as_bytes());
            }
        }
        CodexInputItem::TextToolCall { call, tool, input } => {
            field(b"text-call");
            field(call.as_str().as_bytes());
            field(tool.as_str().as_bytes());
            field(input.as_str().as_bytes());
        }
        CodexInputItem::ToolOutput {
            call,
            output,
            is_error,
        } => {
            field(if *is_error { b"error" } else { b"output" });
            field(call.as_str().as_bytes());
            field(output.as_str().as_bytes());
        }
        CodexInputItem::UserTurnStart => field(b"user_turn_start"),
        CodexInputItem::AssistantResponseStart => field(b"assistant_response_start"),
        CodexInputItem::CompactionTrigger => field(b"compaction_trigger"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::fixtures::{anthropic_request, compat_request, model, user};
    use crate::{
        AnthropicMessagesRequest, ChatGptCodexRequest, OpenAiCompatibleRequest, ReasoningEffort,
    };

    // Each builder issues its model from a catalog loaded for that call alone.
    fn codex(change: impl FnOnce(&mut ChatGptCodexRequest)) -> ProviderRequest {
        let mut request = ChatGptCodexRequest {
            model: model("openai", "gpt-5"),
            input: vec![CodexInputItem::Message(user("hello"))],
            prompt_cache_key: None,
            tools: Vec::new(),
            web_search: None,
            tool_choice: None,
            reasoning: Default::default(),
            turn: Default::default(),
        };
        change(&mut request);
        ProviderRequest::ChatGptCodex(request)
    }

    fn anthropic(change: impl FnOnce(&mut AnthropicMessagesRequest)) -> ProviderRequest {
        let mut request = anthropic_request();
        if let ProviderRequest::AnthropicMessages(request) = &mut request {
            change(request);
        }
        request
    }

    fn compatible(change: impl FnOnce(&mut OpenAiCompatibleRequest)) -> ProviderRequest {
        let mut request = compat_request();
        if let ProviderRequest::OpenAiCompatible(request) = &mut request {
            change(request);
        }
        request
    }

    /// The same prefix under a reloaded catalog matches the digest another
    /// process stored, and so does one whose options only shape the reply or
    /// the cache. An option that changes how the provider renders it does not.
    #[test]
    fn a_digest_survives_a_catalog_reload_and_no_changed_projection() {
        let digest = |request: &ProviderRequest| prefix_digest(request, 1);
        let conversation = grapt_types::PromptCacheTtl::FiveMinutes;
        let cached = crate::AnthropicPromptCache::StablePrefix { conversation };
        for (stored, same) in [
            (codex(|_| {}), codex(|_| {})),
            (codex(|_| {}), codex(|r| r.reasoning.summary = true)),
            (anthropic(|_| {}), anthropic(|_| {})),
            (anthropic(|_| {}), anthropic(|r| r.prompt_cache = cached)),
            (compatible(|_| {}), compatible(|_| {})),
        ] {
            assert!(digest(&stored).is_some());
            assert_eq!(digest(&stored), digest(&same), "{same:?}");
        }
        for (stored, changed) in [
            (codex(|_| {}), codex(|r| r.reasoning.all_turns = true)),
            (
                codex(|_| {}),
                codex(|r| r.reasoning.effort.mode = EffortMode::Chronological),
            ),
            (
                codex(|_| {}),
                codex(|r| r.reasoning.effort.default = Some(ReasoningEffort::High)),
            ),
            (
                anthropic(|_| {}),
                anthropic(|r| r.instruction_mode = AnthropicInstructionMode::Epochs),
            ),
            (
                anthropic(|_| {}),
                anthropic(|r| r.instruction_mode = AnthropicInstructionMode::SystemPrefix),
            ),
            (
                anthropic(|_| {}),
                anthropic(|r| r.thinking = Some(ThinkingConfig::Adaptive)),
            ),
            (
                compatible(|_| {}),
                compatible(|r| r.reasoning_replay = CompatibleReasoningReplay::ReasoningContent),
            ),
        ] {
            assert_ne!(digest(&stored), digest(&changed), "{changed:?}");
        }
    }
}
