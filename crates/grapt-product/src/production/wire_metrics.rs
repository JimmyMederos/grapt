//! Lightweight payload UTF-8 byte breakdown telemetry for provider requests.

use grapt_provider::ProviderRequest;

/// Lightweight byte breakdown of an outgoing request, measured from its
/// typed fields only: the request is neither mutated nor serialized, so
/// wire JSON and prompt-cache bytes are untouched. Category counts are
/// payload UTF-8 bytes (message/tool-result text, tool definitions);
/// boundary markers that emit no vendor bytes count as zero. The
/// estimated payload total is the sum of the four categories; it is not
/// the encoded wire byte count, which also carries JSON framing,
/// images and opaque replay payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WireByteBreakdown {
    pub(super) system_bytes: usize,
    pub(super) tools_bytes: usize,
    pub(super) history_bytes: usize,
    pub(super) tool_results_bytes: usize,
    pub(super) estimated_payload_bytes: usize,
}

pub(super) fn wire_byte_breakdown(request: &ProviderRequest) -> WireByteBreakdown {
    use grapt_provider::{CodexInputItem, MessageRole};
    let (input, system_suffix): (&[CodexInputItem], Option<&str>) = match request {
        ProviderRequest::OpenAiResponses(request) => (&request.input, None),
        ProviderRequest::ChatGptCodex(request) => (&request.input, None),
        ProviderRequest::AnthropicMessages(request) | ProviderRequest::VertexAnthropic(request) => {
            (&request.messages, request.uncached_system_suffix.as_deref())
        }
        ProviderRequest::OpenAiCompatible(request) | ProviderRequest::WatsonxChat(request) => {
            (&request.messages, None)
        }
        ProviderRequest::BedrockConverse(request) => (&request.messages, None),
        ProviderRequest::GoogleGemini(request) | ProviderRequest::VertexGemini(request) => {
            (&request.messages, None)
        }
        ProviderRequest::CohereChat(request) => (&request.messages, None),
    };
    let mut system_bytes = system_suffix.map_or(0, str::len);
    let mut history_bytes = 0usize;
    let mut tool_results_bytes = 0usize;
    for item in input {
        match item {
            CodexInputItem::Message(message) if message.role == MessageRole::System => {
                system_bytes += message.content.len();
            }
            CodexInputItem::ToolOutput { output, .. } => {
                tool_results_bytes += output.as_str().len();
            }
            CodexInputItem::ImageToolOutput { output, .. } => {
                tool_results_bytes += output.as_str().len();
            }
            item => history_bytes += item_payload_bytes(item),
        }
    }
    let tools_bytes = request
        .tools()
        .iter()
        .map(|tool| {
            tool.name.len()
                + tool.description.as_deref().map_or(0, str::len)
                + tool.input_schema.len()
        })
        .sum();
    WireByteBreakdown {
        system_bytes,
        tools_bytes,
        history_bytes,
        tool_results_bytes,
        estimated_payload_bytes: system_bytes + tools_bytes + history_bytes + tool_results_bytes,
    }
}

fn item_payload_bytes(item: &grapt_provider::CodexInputItem) -> usize {
    use grapt_provider::CodexInputItem;
    match item {
        CodexInputItem::AssistantResponseStart
        | CodexInputItem::UserTurnStart
        | CodexInputItem::CompactionTrigger => 0,
        CodexInputItem::EffortUpdate(value) => format!("{value:?}").len(),
        // Opaque replay payloads are not exposed as typed bytes; count
        // only the items whose payload this breakdown can measure.
        CodexInputItem::ProviderReplay(_) => 0,
        CodexInputItem::CompatibleReasoning(text) => text.as_str().len(),
        CodexInputItem::Message(message) => message.content.len(),
        CodexInputItem::ImageUser { text, .. } => text.as_str().len(),
        CodexInputItem::ToolCall { arguments, .. } => arguments.as_str().len(),
        CodexInputItem::TextToolCall { input, .. } => input.as_str().len(),
        CodexInputItem::ToolOutput { output, .. }
        | CodexInputItem::ImageToolOutput { output, .. } => output.as_str().len(),
    }
}
