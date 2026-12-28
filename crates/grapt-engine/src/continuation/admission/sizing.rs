//! Request input extraction, conservative token-unit sizing and reserve fitting.

use grapt_provider::{CodexInputItem, ProviderRequest};
use grapt_types::ContextFailure;

pub fn input(request: &ProviderRequest) -> &[CodexInputItem] {
    match request {
        ProviderRequest::OpenAiResponses(request) => &request.input,
        ProviderRequest::ChatGptCodex(request) => &request.input,
        ProviderRequest::AnthropicMessages(request) | ProviderRequest::VertexAnthropic(request) => {
            &request.messages
        }
        ProviderRequest::OpenAiCompatible(request) | ProviderRequest::WatsonxChat(request) => {
            &request.messages
        }
        ProviderRequest::BedrockConverse(request) => &request.messages,
        ProviderRequest::GoogleGemini(request) | ProviderRequest::VertexGemini(request) => {
            &request.messages
        }
        ProviderRequest::CohereChat(request) => &request.messages,
    }
}

pub fn input_mut(request: &mut ProviderRequest) -> &mut Vec<CodexInputItem> {
    match request {
        ProviderRequest::OpenAiResponses(request) => &mut request.input,
        ProviderRequest::ChatGptCodex(request) => &mut request.input,
        ProviderRequest::AnthropicMessages(request) | ProviderRequest::VertexAnthropic(request) => {
            &mut request.messages
        }
        ProviderRequest::OpenAiCompatible(request) | ProviderRequest::WatsonxChat(request) => {
            &mut request.messages
        }
        ProviderRequest::BedrockConverse(request) => &mut request.messages,
        ProviderRequest::GoogleGemini(request) | ProviderRequest::VertexGemini(request) => {
            &mut request.messages
        }
        ProviderRequest::CohereChat(request) => &mut request.messages,
    }
}

pub const OUTPUT_RESERVE: u32 = 16_384;

/// A summary request's default output reserve on normal windows.
pub(super) const SUMMARY_OUTPUT_RESERVE: u32 = 8192;
/// Minimum output reserve a summary request keeps on small windows when the
/// window itself can afford it.
const MIN_SUMMARY_OUTPUT_RESERVE: u32 = 1024;
pub const HEADROOM: u64 = 4096;

/// Output tokens reserved for a summary request in a `budget`-token window:
/// [`SUMMARY_OUTPUT_RESERVE`] on 64K+ windows, scaled to one eighth of smaller
/// windows (floored at 1,024 where a quarter of the window allows) so 16K–24K
/// models still leave room for the summary framing and quoted history.
pub fn summary_output_reserve(budget: u64) -> u32 {
    let eighth = u32::try_from(budget / 8).unwrap_or(SUMMARY_OUTPUT_RESERVE);
    let quarter = u32::try_from(budget / 4).unwrap_or(SUMMARY_OUTPUT_RESERVE);
    eighth
        .clamp(MIN_SUMMARY_OUTPUT_RESERVE, SUMMARY_OUTPUT_RESERVE)
        .min(quarter)
        .max(1)
}

pub fn estimate(request: &ProviderRequest) -> Result<u64, ContextFailure> {
    let items = input(request);
    // Fixed envelope and per-item framing are charged in addition to UTF-8
    // bytes. This is an estimate for byte tokenizers, not observed usage.
    let mut count = 256u64;
    for item in items {
        count = count
            .checked_add(item_charge(item)?)
            .ok_or(ContextFailure::CompactionFailed)?;
    }
    if let ProviderRequest::AnthropicMessages(request) | ProviderRequest::VertexAnthropic(request) =
        request
    {
        if let Some(suffix) = request
            .uncached_system_suffix
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            count = add(count, suffix.len(), 64)?;
        }
    }
    if let Some(search) = request.web_search() {
        count = add(count, search.encoded_bytes(), 128)?;
    }
    if let Some(search) = request.anthropic_web_search() {
        count = add(count, search.encoded_bytes(), 128)?;
    }
    for tool in request.tools() {
        let bytes = tool
            .name
            .len()
            .saturating_add(tool.description.as_ref().map_or(0, String::len))
            .saturating_add(tool.input_schema.len());
        let bytes = match &tool.input_format {
            grapt_provider::ToolInputFormat::Json => bytes,
            grapt_provider::ToolInputFormat::Text { grammar } => {
                bytes.saturating_add(grammar.len())
            }
        };
        count = add(count, bytes, 128)?;
    }
    Ok(count)
}

/// The local units of the reasoning replays `request` carries: Responses
/// reasoning and Anthropic or Bedrock thinking.
pub(super) fn reasoning_units(request: &ProviderRequest) -> Result<u64, ContextFailure> {
    input(request)
        .iter()
        .filter(|item| {
            matches!(item, CodexInputItem::ProviderReplay(replay)
                if replay.is_responses_reasoning()
                    || replay.is_anthropic_thinking()
                    || replay.is_bedrock_thinking())
        })
        .try_fold(0u64, |units, item| {
            units
                .checked_add(item_charge(item)?)
                .ok_or(ContextFailure::CompactionFailed)
        })
}

/// `request`'s input content bytes (split text vs image), as the history reader
/// bounds them. Leading system instruction messages are assembled around the
/// bounded history (and carried outside `messages` on Anthropic), so excluding
/// them keeps admission aligned with what the history reader admitted.
pub(super) fn context_bytes(request: &ProviderRequest) -> crate::continuation::rows::ContextBytes {
    use crate::continuation::rows::{context_item_sizes, ContextBytes};
    input(request)
        .iter()
        .skip_while(|item| {
            matches!(
                item,
                CodexInputItem::Message(message)
                    if message.role == grapt_provider::MessageRole::System
            )
        })
        .map(context_item_sizes)
        .fold(ContextBytes::default(), ContextBytes::saturating_add)
}

/// One history item's local admission units, including framing, identities
/// and image tokens. Working-set retention must charge the same item.
pub(in crate::continuation) fn item_charge(item: &CodexInputItem) -> Result<u64, ContextFailure> {
    if matches!(item, CodexInputItem::AssistantResponseStart) {
        return Ok(0);
    }
    let mut count = 0;
    let bytes = match item {
        CodexInputItem::EffortUpdate(value) => value.as_str().len(),
        CodexInputItem::Message(message) => return message_charge(&message.content),
        CodexInputItem::ImageUser {
            text: output,
            images,
        }
        | CodexInputItem::ImageToolOutput { output, images, .. } => {
            count = add(count, 0, images.estimated_tokens())?;
            output.as_str().len()
        }
        CodexInputItem::CompatibleReasoning(text) => text.as_str().len(),
        CodexInputItem::ProviderReplay(replay) => replay.byte_len(),
        CodexInputItem::ToolCall {
            call,
            tool,
            arguments,
        }
        | CodexInputItem::TextToolCall {
            call,
            tool,
            input: arguments,
        } => call
            .as_str()
            .len()
            .saturating_add(tool.as_str().len())
            .saturating_add(arguments.as_str().len()),
        CodexInputItem::ToolOutput { call, output, .. } => {
            call.as_str().len().saturating_add(output.as_str().len())
        }
        CodexInputItem::AssistantResponseStart
        | CodexInputItem::UserTurnStart
        | CodexInputItem::CompactionTrigger => 0,
    };
    add(count, bytes, 64)
}

/// One message's local admission units: its text and per-item framing.
pub fn message_charge(content: &str) -> Result<u64, ContextFailure> {
    add(0, content.len(), 64)
}

fn add(count: u64, bytes: usize, framing: u64) -> Result<u64, ContextFailure> {
    u64::try_from(bytes)
        .ok()
        .and_then(|bytes| count.checked_add(bytes))
        .and_then(|count| count.checked_add(framing))
        .ok_or(ContextFailure::CompactionFailed)
}

/// The output reserved for `request` in a `budget`-token window: the bound it
/// names, in full, or else the product default. Codex carries no bound on the
/// wire. A request naming none lets the provider use what the window leaves,
/// so the default never takes more than a quarter of a small window: in a
/// 32K window it would otherwise leave history about a third of it.
pub fn output_reserve(request: &ProviderRequest, budget: u64) -> u32 {
    let default =
        u32::try_from(budget / 4).map_or(OUTPUT_RESERVE, |quarter| quarter.min(OUTPUT_RESERVE));
    let named = |bound: Option<grapt_provider::MaxOutputTokens>| {
        bound.map_or(default, grapt_provider::MaxOutputTokens::value)
    };
    match request {
        ProviderRequest::OpenAiResponses(request) => named(request.max_output_tokens),
        ProviderRequest::AnthropicMessages(request) | ProviderRequest::VertexAnthropic(request) => {
            request.max_tokens.value()
        }
        ProviderRequest::BedrockConverse(request) => request.max_tokens.value(),
        ProviderRequest::OpenAiCompatible(request) | ProviderRequest::WatsonxChat(request) => {
            named(request.max_tokens)
        }
        ProviderRequest::GoogleGemini(request) | ProviderRequest::VertexGemini(request) => {
            named(request.max_tokens)
        }
        ProviderRequest::CohereChat(request) => named(request.max_tokens),
        ProviderRequest::ChatGptCodex(_) => default,
    }
}

/// Can uncalibrated admission charge the fixed instructions and tools a
/// unit per byte and still carry the summary we budget for? A slightly
/// smaller prefix can make a previously usable small window impossible to
/// compact. Admission, trim and the rebuilt request must agree on this test.
/// The actual history and summary are still charged in full.
pub fn envelope_fits(units: u64, reserve: u32, budget: u64) -> bool {
    fits(
        units.saturating_add(u64::from(summary_output_reserve(budget))),
        reserve,
        budget,
    )
}

/// Admission compares an input count with the model's advertised maximum
/// (`budget`) minus the output reserve and headroom: the operating threshold.
/// The maximum itself is never lowered.
pub fn fits(input: u64, reserve: u32, budget: u64) -> bool {
    input
        .checked_add(u64::from(reserve))
        .and_then(|sum| sum.checked_add(HEADROOM))
        .is_some_and(|sum| sum < budget)
}
