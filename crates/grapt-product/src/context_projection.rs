//! A bounded request view that preserves governing context and live tool pairs.
use crate::continuation::admission::{input, input_mut};
use grapt_provider::{CodexInputItem, InputMessage, MessageRole, ProviderRequest};
use std::collections::BTreeSet;

/// Build a request projection without changing durable conversation history:
/// its estimate, or `None`, leaving `original` untouched, when dropping every
/// droppable exchange still does not bring it within `limit`.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ContextTrimError {
    #[error("context trim has an invalid protected input boundary")]
    InvalidProtectedBoundary,
    #[error("{0}")]
    Estimate(#[from] grapt_provider::RequestEncodingError),
}

pub(crate) fn trim(
    original: &mut ProviderRequest,
    history_start: usize,
    protected_from: usize,
    label: &str,
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
) -> Result<Option<u64>, ContextTrimError> {
    // Hooks, mail and the complete live exchange follow the current input.
    // Prefix instructions (including authorization) stay byte-for-byte.
    if protected_from < history_start || protected_from > input(original).len() {
        return Err(ContextTrimError::InvalidProtectedBoundary);
    }
    let mut projected = original.clone();
    let request = &mut projected;
    let (history_start, protected_from) = if let ProviderRequest::BedrockConverse(bedrock) = request
    {
        // Converse binds reasoning to all preceding messages. The projection
        // adds a system instruction and can also remove preceding exchanges.
        let mut index = 0;
        let mut removed_before_history = 0;
        let mut removed_before_protected = 0;
        bedrock.messages.retain(|item| {
            let keep = !matches!(item, CodexInputItem::ProviderReplay(replay) if replay.is_bedrock_thinking());
            if !keep {
                removed_before_history += usize::from(index < history_start);
                removed_before_protected += usize::from(index < protected_from);
            }
            index += 1;
            keep
        });
        (
            history_start - removed_before_history,
            protected_from - removed_before_protected,
        )
    } else {
        (history_start, protected_from)
    };
    let rows = input(request);
    let mut users: Vec<_> = (history_start..protected_from)
        .filter(|index| is_user(&rows[*index]))
        .collect();
    users.push(protected_from);
    let candidates: Vec<_> = users
        .windows(2)
        .skip(1)
        .filter(|pair| complete_exchange(&rows[pair[0]..pair[1]]))
        .map(|pair| (pair[0], pair[1]))
        .collect();
    // The first retained user item is the original task or authoritative
    // continuation anchor. Keep it, the current input, all system updates,
    // and whole recent exchanges; older completed turns go first.
    input_mut(request).insert(
        history_start,
        CodexInputItem::Message(InputMessage {
            role: MessageRole::System,
            content: label.into(),
        }),
    );
    let mut removed = 0;
    let mut after = encoding.estimate(request)?;
    for (start, end) in candidates {
        if after <= limit {
            break;
        }
        input_mut(request).drain(start + 1 - removed..end + 1 - removed);
        removed += end - start;
        after = encoding.estimate(request)?;
    }
    if after > limit {
        return Ok(None);
    }
    *original = projected;
    Ok(Some(after))
}

fn is_user(item: &CodexInputItem) -> bool {
    matches!(
        item,
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            ..
        }) | CodexInputItem::ImageUser { .. }
    )
}
/// Whether `items`, one user input up to the next, can be omitted whole.
/// Exchange-local reasoning and Gemini part replays go with the call or text
/// they are paired to. Prefix-bound Converse reasoning was already stripped.
/// A provider
/// compaction item stands for all history before it, a system item or effort
/// update governs what follows, so an exchange holding one is kept.
fn complete_exchange(items: &[CodexInputItem]) -> bool {
    let mut calls = BTreeSet::new();
    let mut outputs = BTreeSet::new();
    for item in items {
        match item {
            CodexInputItem::Message(InputMessage {
                role: MessageRole::System,
                ..
            })
            | CodexInputItem::EffortUpdate(_) => return false,
            CodexInputItem::ProviderReplay(replay) if replay.is_responses_compaction() => {
                return false;
            }
            CodexInputItem::ToolCall { call, .. } | CodexInputItem::TextToolCall { call, .. }
                if !calls.insert(call) =>
            {
                return false;
            }
            CodexInputItem::ToolOutput { call, .. }
            | CodexInputItem::ImageToolOutput { call, .. }
                if !outputs.insert(call) =>
            {
                return false;
            }
            _ => {}
        }
    }
    calls == outputs
        && items
            .iter()
            .any(|item| matches!(item, CodexInputItem::AssistantResponseStart))
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_provider::{CodexToolText, ProviderReplay};
    use grapt_types::ToolCallId;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn text(value: &str) -> Result<CodexToolText, String> {
        CodexToolText::try_new(value.to_owned()).map_err(|error| format!("{error:?}"))
    }

    fn message(role: MessageRole, content: &str) -> CodexInputItem {
        CodexInputItem::Message(InputMessage {
            role,
            content: content.to_owned(),
        })
    }

    fn replay(
        model: &grapt_types::ModelRef,
        artifact: serde_json::Value,
    ) -> Result<CodexInputItem, String> {
        ProviderReplay::restore(
            model.provider().clone(),
            model.model().clone(),
            model.variant().cloned(),
            &artifact.to_string(),
        )
        .map(CodexInputItem::ProviderReplay)
        .map_err(|error| error.to_string())
    }

    /// Instructions, the task, one older exchange carrying `older` replay
    /// beside a large tool result, a newer exchange, and the current input.
    fn history(older: CodexInputItem) -> Result<Vec<CodexInputItem>, String> {
        let call = ToolCallId::new("call_older").ok_or("call")?;
        Ok(vec![
            message(MessageRole::System, "instructions"),
            message(MessageRole::User, "the task"),
            CodexInputItem::AssistantResponseStart,
            message(MessageRole::Assistant, "started"),
            message(MessageRole::User, "older input"),
            CodexInputItem::AssistantResponseStart,
            older,
            CodexInputItem::ToolCall {
                call: call.clone(),
                tool: grapt_provider::ToolName::new("read").ok_or("tool")?,
                arguments: text("{}")?,
            },
            CodexInputItem::ToolOutput {
                call,
                output: text(&"o".repeat(64 * 1024))?,
                is_error: false,
            },
            message(MessageRole::User, "newer input"),
            CodexInputItem::AssistantResponseStart,
            message(MessageRole::Assistant, "done"),
            message(MessageRole::User, "current input"),
        ])
    }

    /// A request carrying `messages`; what trim omits is family-independent.
    fn request(model: &grapt_types::ModelRef, messages: Vec<CodexInputItem>) -> ProviderRequest {
        ProviderRequest::OpenAiResponses(grapt_provider::OpenAiResponsesRequest {
            model: model.clone(),
            input: messages,
            prompt_cache_key: None,
            max_output_tokens: None,
            tools: Vec::new(),
            web_search: None,
            tool_choice: None,
        })
    }

    /// Trim `request` below its size by most of its older tool result, and
    /// check the older exchange went whole, or the request is untouched.
    fn assert_trim(request: &ProviderRequest, omitted: bool) -> TestResult {
        let encoding = grapt_provider::RequestEncoding::default();
        let rows = input(request).len();
        let before = encoding.estimate(request)?;
        let mut trimmed = request.clone();
        let limit = before - 32 * 1024;
        let after = trim(&mut trimmed, 1, rows - 1, "trimmed", &encoding, limit)?;
        assert_eq!(after.is_some(), omitted, "{:?}", request.family());
        if !omitted {
            assert_eq!(&trimmed, request, "a refused trim changed the request");
            return Ok(());
        }
        let kept = input(&trimmed);
        assert!(!kept
            .iter()
            .any(|item| matches!(item, CodexInputItem::ProviderReplay(_))));
        assert!(!kept
            .iter()
            .any(|item| matches!(item, CodexInputItem::ToolCall { .. })));
        for content in ["instructions", "the task", "newer input", "current input"] {
            assert!(
                kept.iter()
                    .any(|item| matches!(item, CodexInputItem::Message(m) if m.content == content)),
                "trim lost {content}"
            );
        }
        Ok(())
    }

    /// Degraded trim omits an older exchange that carries thinking, reasoning
    /// or a Gemini part whole, replay and all; it keeps refusing to omit a
    /// provider compaction item, which stands for the history before it.
    #[test]
    fn trim_omits_whole_exchanges_carrying_reasoning_replay() -> TestResult {
        let model = crate::production::tests::projection_target()?
            .model_ref()
            .clone();
        let binding = vec![0u8; 32];
        let cases = [
            (
                serde_json::json!({"kind": "anthropic-thinking-v2", "thinking": "weigh the read",
                    "signature": "signed", "binding": binding}),
                true,
            ),
            (
                serde_json::json!({"kind": "openai-reasoning-v1", "binding": binding, "item": {
                    "type": "reasoning", "id": "rs_older", "summary": [], "encrypted_content": "e"}}),
                true,
            ),
            (
                serde_json::json!({"kind": "gemini-part-v1", "binding": binding,
                    "item": {"text": "", "thoughtSignature": "signed"}}),
                true,
            ),
            (
                serde_json::json!({"kind": "openai-compaction-v1", "binding": binding, "item": {
                    "type": "compaction", "id": "cmp_older", "encrypted_content": "c"}}),
                false,
            ),
        ];
        for (artifact, omitted) in cases {
            let older = replay(&model, artifact)?;
            assert_trim(&request(&model, history(older)?), omitted)?;
        }
        Ok(())
    }
    #[test]
    fn trimmed_bedrock_wire_omits_reasoning_signed_for_the_old_prefix() -> TestResult {
        let model = crate::production::tests::projection_targets(
            grapt_provider::ProtocolFamily::BedrockConverse,
        )?
        .issue()?
        .model_ref()
        .clone();
        let signature = |signature: &str| {
            replay(
                &model,
                serde_json::json!({
                    "kind": "bedrock-reasoning-v1",
                    "binding": vec![0u8; 32],
                    "item": {"reasoningText": {"text": "consider the request", "signature": signature}}
                }),
            )
        };
        let later = signature("later-fixture-signature")?;
        let mut messages = history(signature("older-fixture-signature")?)?;
        messages.insert(11, later.clone());
        let mut request =
            ProviderRequest::BedrockConverse(grapt_provider::BedrockConverseRequest {
                model,
                messages,
                max_tokens: grapt_provider::MaxOutputTokens::new(4096).ok_or("output bound")?,
                tools: Vec::new(),
                tool_choice: None,
            });

        // The estimator serializes the native Converse body. Check the later
        // block is encodable before trimming and cannot change the wire size after.
        let encoding = grapt_provider::RequestEncoding::default();
        let before = encoding.estimate(&request)?;
        let mut unsigned = request.clone();
        input_mut(&mut unsigned).retain(|item| item != &later);
        assert!(before > encoding.estimate(&unsigned)?);
        let protected_from = input(&request).len() - 1;
        let bytes = trim(
            &mut request,
            1,
            protected_from,
            "trimmed",
            &encoding,
            before - 32 * 1024,
        )?
        .ok_or("the older exchange should fit after dropping it")?;

        assert!(input(&request).iter().any(
            |item| matches!(item, CodexInputItem::Message(message) if message.content == "newer input")
        ));
        assert!(!input(&request).iter().any(
            |item| matches!(item, CodexInputItem::Message(message) if message.content == "older input")
        ));
        input_mut(&mut request).retain(|item| !matches!(item, CodexInputItem::ProviderReplay(_)));
        assert_eq!(bytes, encoding.estimate(&request)?);
        input_mut(&mut request).insert(6, later);
        assert!(encoding.estimate(&request)? > bytes);
        Ok(())
    }
}
