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
    trimmable_failed_users: &BTreeSet<usize>,
    label: &str,
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
) -> Result<Option<u64>, ContextTrimError> {
    let (projected, after) = project(
        original,
        (history_start, protected_from),
        trimmable_failed_users,
        label,
        encoding,
        limit,
    )?;
    if after > limit {
        return Ok(None);
    }
    *original = projected;
    Ok(Some(after))
}

/// The same projection toward `limit` for a retry that must only come out
/// smaller than `original`, whose failing bound nothing measured: what it
/// reaches is kept whenever it is strictly smaller, even short of `limit`.
/// `None`, leaving `original` untouched, when nothing could be shed.
pub(crate) fn shrink(
    original: &mut ProviderRequest,
    history_start: usize,
    protected_from: usize,
    trimmable_failed_users: &BTreeSet<usize>,
    label: &str,
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
) -> Result<Option<u64>, ContextTrimError> {
    let before = encoding.estimate(original)?;
    let (projected, after) = project(
        original,
        (history_start, protected_from),
        trimmable_failed_users,
        label,
        encoding,
        limit,
    )?;
    if after >= before {
        return Ok(None);
    }
    *original = projected;
    Ok(Some(after))
}

/// The smallest projection [`trim`] reaches: every droppable exchange gone,
/// any summary cut to its marker and every proven failed historical input
/// replaced. No trimmed request comes below it with the same protected tail.
pub(crate) fn floor(
    original: &ProviderRequest,
    history_start: usize,
    protected_from: usize,
    trimmable_failed_users: &BTreeSet<usize>,
    label: &str,
    encoding: &grapt_provider::RequestEncoding,
) -> Result<ProviderRequest, ContextTrimError> {
    let floor = project(
        original,
        (history_start, protected_from),
        trimmable_failed_users,
        label,
        encoding,
        0,
    )?;
    Ok(floor.0)
}

/// `original` projected toward `limit`, older context going first, and its
/// estimate, which can still exceed `limit`.
fn project(
    original: &ProviderRequest,
    (history_start, protected_from): (usize, usize),
    trimmable_failed_users: &BTreeSet<usize>,
    label: &str,
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
) -> Result<(ProviderRequest, u64), ContextTrimError> {
    // Hooks, mail and the complete live exchange follow the current input.
    // Prefix instructions (including authorization) stay byte-for-byte.
    if protected_from < history_start || protected_from > input(original).len() {
        return Err(ContextTrimError::InvalidProtectedBoundary);
    }
    let mut projected = original.clone();
    let request = &mut projected;
    let (history_start, protected_from, mut trimmable_failed) = strip_bedrock_thinking(
        request,
        history_start,
        protected_from,
        trimmable_failed_users,
    );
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
    trimmable_failed = trimmable_failed.into_iter().map(|at| at + 1).collect();
    let mut removed = 0;
    let mut after = encoding.estimate(request)?;
    for (start, end) in candidates {
        if after <= limit {
            break;
        }
        let drain_start = start + 1 - removed;
        let drain_end = end + 1 - removed;
        let width = end - start;
        input_mut(request).drain(drain_start..drain_end);
        trimmable_failed = trimmable_failed
            .into_iter()
            .filter_map(|at| {
                if at < drain_start {
                    Some(at)
                } else if at >= drain_end {
                    Some(at - width)
                } else {
                    None
                }
            })
            .collect();
        removed += width;
        after = encoding.estimate(request)?;
    }
    // A committed summary can itself exceed the window. Only recovery
    // projects a shorter view. Keep the recovery reference, exact users and
    // live exchanges, and leave the stored summary available for later use.
    if after > limit {
        let history = &input(request)[history_start + 1..protected_from + 1 - removed];
        if let Some(offset) = summary_position(history) {
            let index = history_start + 1 + offset;
            let marker = "\n[Summary shortened to fit. Use read_history for omitted details.]";
            let excess = usize::try_from(after - limit).unwrap_or(usize::MAX);
            if let CodexInputItem::Message(message) = &mut input_mut(request)[index] {
                let text = &mut message.content;
                let keep = text
                    .len()
                    .saturating_sub(excess)
                    .saturating_sub(marker.len() + 1);
                text.truncate(text.floor_char_boundary(keep));
                text.push_str(marker);
            }
            after = encoding.estimate(request)?;
        }
    }
    if after > limit {
        after = omit_failed_trimmable_users(
            request,
            history_start + 1,
            protected_from + 1 - removed,
            &trimmable_failed,
            encoding,
            limit,
            after,
        )?;
    }
    // A committed provider compaction that no longer fits is never part of
    // an omissible exchange; the history it stood for is still durable. Only
    // a trimmed retry replaces it, so it cannot hold the Session over its
    // bound for good. A small item can encode smaller than the notice that
    // would stand for it: it is replaced only where that strictly shrinks the
    // request, so no projection, the floor included, grows from it.
    if after > limit {
        let mut omitted = request.clone();
        omit_provider_compactions(
            &mut omitted,
            history_start + 1,
            protected_from + 1 - removed,
        );
        let smaller = encoding.estimate(&omitted)?;
        if smaller < after {
            *request = omitted;
            after = smaller;
        }
    }
    Ok((projected, after))
}

/// Replace the provider compaction items in `start..end` with one notice,
/// which names `read_history` only where the request offers it.
fn omit_provider_compactions(request: &mut ProviderRequest, start: usize, end: usize) {
    const OMITTED: &str = "[Earlier history the provider compacted is omitted: its compaction item no longer fits this request.";
    let notice = if request
        .tools()
        .iter()
        .any(|tool| tool.name == grapt_extensions::tool_names::READ_HISTORY_TOOL)
    {
        format!("{OMITTED} Use read_history to inspect that history.]")
    } else {
        format!("{OMITTED} That history stays in durable session history, which no tool in this request reads.]")
    };
    let rows = input_mut(request);
    let mut end = end.min(rows.len());
    let (mut index, mut noticed) = (start, false);
    while index < end {
        if !matches!(&rows[index], CodexInputItem::ProviderReplay(replay) if replay.is_responses_compaction())
        {
            index += 1;
        } else if noticed {
            rows.remove(index);
            end -= 1;
        } else {
            rows[index] = CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: notice.clone(),
            });
            (index, noticed) = (index + 1, true);
        }
    }
}

fn strip_bedrock_thinking(
    request: &mut ProviderRequest,
    history_start: usize,
    protected_from: usize,
    trimmable_failed_users: &BTreeSet<usize>,
) -> (usize, usize, BTreeSet<usize>) {
    let ProviderRequest::BedrockConverse(bedrock) = request else {
        return (
            history_start,
            protected_from,
            trimmable_failed_users.clone(),
        );
    };
    // Converse binds reasoning to all preceding messages. The projection
    // adds a system instruction and can also remove preceding exchanges.
    let mut index = 0;
    let mut stripped = Vec::new();
    bedrock.messages.retain(|item| {
        let keep =
            !matches!(item, CodexInputItem::ProviderReplay(replay) if replay.is_bedrock_thinking());
        if !keep {
            stripped.push(index);
        }
        index += 1;
        keep
    });
    let shift = |at: usize| at - stripped.partition_point(|removed| *removed < at);
    let shifted_failed = trimmable_failed_users
        .iter()
        .filter(|at| stripped.binary_search(at).is_err())
        .map(|at| shift(*at))
        .collect();
    (shift(history_start), shift(protected_from), shifted_failed)
}

/// Last-resort trim when dropping older completed exchanges and shortening any
/// summary still exceeds `limit`: replace only proven failed historical user
/// inputs (`trimmable_failed`, never live steers or the initial task anchor)
/// with a short recovery notice.
fn omit_failed_trimmable_users(
    request: &mut ProviderRequest,
    start: usize,
    end: usize,
    trimmable_failed: &BTreeSet<usize>,
    encoding: &grapt_provider::RequestEncoding,
    limit: u64,
    mut after: u64,
) -> Result<u64, ContextTrimError> {
    const NOTICE: &str = "[Earlier user input omitted to fit after compaction made no progress. Use read_history to inspect it.]";
    let first_user = (start..end).find(|index| is_user(&input(request)[*index]));
    for &index in trimmable_failed {
        if after <= limit {
            break;
        }
        if index < start || index >= end || Some(index) == first_user {
            continue;
        }
        let item = &mut input_mut(request)[index];
        if !is_user(item)
            || matches!(
                item,
                CodexInputItem::Message(message) if message.content.len() <= NOTICE.len()
            )
        {
            continue;
        }
        *item = CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: NOTICE.into(),
        });
        after = encoding.estimate(request)?;
    }
    Ok(after)
}

/// The retained prefix ends with the recovery reference and the labelled
/// assistant summary, before any ordinary assistant response starts.
fn summary_position(history: &[CodexInputItem]) -> Option<usize> {
    use grapt_engine::continuation::retained_users::SUMMARY_LABEL;
    history
        .iter()
        .take_while(|item| !matches!(item, CodexInputItem::AssistantResponseStart))
        .position(|item| {
            matches!(item, CodexInputItem::Message(message)
            if message.role == MessageRole::Assistant && message.content.starts_with(SUMMARY_LABEL))
        })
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
        let after = trim(
            &mut trimmed,
            1,
            rows - 1,
            &BTreeSet::new(),
            "trimmed",
            &encoding,
            limit,
        )?;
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
            &BTreeSet::new(),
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

    /// A committed provider compaction too large for the bound is the last
    /// thing a trimmed retry replaces: one notice stands for the history it
    /// covered, and the task and current input stay exact.
    #[test]
    fn trim_replaces_an_unusable_provider_compaction_with_a_notice() -> TestResult {
        let model = crate::production::tests::projection_target()?
            .model_ref()
            .clone();
        let compaction = |id: &str| {
            replay(
                &model,
                serde_json::json!({"kind": "openai-compaction-v1", "binding": vec![0u8; 32],
                    "item": {"type": "compaction", "id": id, "encrypted_content": "c".repeat(20_000)}}),
            )
        };
        let messages = vec![
            message(MessageRole::System, "instructions"),
            message(MessageRole::User, "the task"),
            compaction("cmp_first")?,
            compaction("cmp_second")?,
            message(MessageRole::User, "current input"),
        ];
        let encoding = grapt_provider::RequestEncoding::default();
        let mut trimmed = request(&model, messages);
        let limit = encoding.estimate(&trimmed)? - 32 * 1024;
        let after = trim(&mut trimmed, 1, 4, &BTreeSet::new(), "t", &encoding, limit)?;
        assert!(after.is_some_and(|after| after <= limit), "{after:?}");
        let kept = input(&trimmed);
        assert!(!kept
            .iter()
            .any(|item| matches!(item, CodexInputItem::ProviderReplay(_))));
        let notices = kept.iter().filter(|item| matches!(item, CodexInputItem::Message(m) if m.content.contains("provider compacted is omitted"))).count();
        assert_eq!(notices, 1);
        for content in ["instructions", "the task", "current input"] {
            assert!(kept
                .iter()
                .any(|item| matches!(item, CodexInputItem::Message(m) if m.content == content)));
        }
        Ok(())
    }

    /// The notice standing for an omitted provider compaction recommends
    /// `read_history` only where the request as sent offers it: a hook or a
    /// policy that removed it leaves a notice naming no call the model
    /// cannot make.
    #[test]
    fn the_compaction_notice_names_read_history_only_where_it_is_offered() -> TestResult {
        let model = crate::production::tests::projection_target()?
            .model_ref()
            .clone();
        let compaction = replay(
            &model,
            serde_json::json!({"kind": "openai-compaction-v1", "binding": vec![0u8; 32],
                "item": {"type": "compaction", "id": "cmp_tools", "encrypted_content": "c".repeat(20_000)}}),
        )?;
        let encoding = grapt_provider::RequestEncoding::default();
        for offered in [true, false] {
            let mut trimmed = request(
                &model,
                vec![
                    message(MessageRole::System, "instructions"),
                    message(MessageRole::User, "the task"),
                    compaction.clone(),
                    message(MessageRole::User, "current input"),
                ],
            );
            if offered {
                if let ProviderRequest::OpenAiResponses(request) = &mut trimmed {
                    request.tools.push(grapt_provider::ToolDefinition {
                        input_format: grapt_provider::ToolInputFormat::Json,
                        name: grapt_extensions::tool_names::READ_HISTORY_TOOL.into(),
                        description: None,
                        input_schema: "{}".into(),
                    });
                }
            }
            let limit = encoding.estimate(&trimmed)? - 16 * 1024;
            let after = trim(&mut trimmed, 1, 3, &BTreeSet::new(), "t", &encoding, limit)?;
            assert!(after.is_some(), "{offered}");
            let notice = input(&trimmed)
                .iter()
                .find_map(|item| match item {
                    CodexInputItem::Message(m)
                        if m.content.contains("provider compacted is omitted") =>
                    {
                        Some(m.content.clone())
                    }
                    _ => None,
                })
                .ok_or("no notice")?;
            assert_eq!(notice.contains("read_history"), offered, "{notice}");
        }
        Ok(())
    }

    /// A provider compaction item smaller than the notice that would stand
    /// for it is kept: replacing it would make the floor, and any trimmed
    /// projection, larger than keeping it, and so refuse mail that fits.
    #[test]
    fn the_floor_never_grows_by_replacing_a_tiny_provider_compaction() -> TestResult {
        let model = crate::production::tests::projection_target()?
            .model_ref()
            .clone();
        let tiny = replay(
            &model,
            serde_json::json!({"kind": "openai-compaction-v1", "binding": vec![0u8; 32],
                "item": {"type": "compaction", "id": "cmp_tiny", "encrypted_content": "c"}}),
        )?;
        let original = request(
            &model,
            vec![
                message(MessageRole::System, "instructions"),
                message(MessageRole::User, "the task"),
                tiny,
                message(MessageRole::User, "current input"),
            ],
        );
        let encoding = grapt_provider::RequestEncoding::default();
        let floor = floor(&original, 1, 3, &BTreeSet::new(), "t", &encoding)?;
        let rows = input(&floor);
        assert!(rows
            .iter()
            .any(|item| matches!(item, CodexInputItem::ProviderReplay(_))));
        assert!(!rows.iter().any(|item| matches!(item,
            CodexInputItem::Message(m) if m.content.contains("provider compacted is omitted"))));
        // Replacing it instead is strictly larger than the floor kept.
        let mut replaced = floor.clone();
        omit_provider_compactions(&mut replaced, 2, input(&floor).len());
        assert!(encoding.estimate(&floor)? < encoding.estimate(&replaced)?);
        Ok(())
    }

    #[test]
    fn trim_protects_live_steer_and_only_replaces_proven_failed_users() -> TestResult {
        let model = crate::production::tests::projection_target()?
            .model_ref()
            .clone();
        let steer_text = "s".repeat(12_000);
        let messages = vec![
            CodexInputItem::Message(InputMessage {
                role: MessageRole::System,
                content: "instructions".into(),
            }),
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: "the task".into(),
            }),
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: steer_text.clone(),
            }),
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: "latest steer".into(),
            }),
        ];
        let base = request(&model, messages);
        let encoding = grapt_provider::RequestEncoding::default();
        let limit = encoding.estimate(&base)?.saturating_sub(4_000);
        // Without proven-failed marking, the live steer must never be omitted.
        let mut live = base.clone();
        assert!(trim(
            &mut live,
            1,
            3,
            &BTreeSet::new(),
            "trimmed",
            &encoding,
            limit
        )?
        .is_none());
        assert_eq!(live, base);
        // With proven-failed marking, only that index is replaced to fit.
        let mut failed = base;
        let proven = BTreeSet::from([2usize]);
        assert!(trim(&mut failed, 1, 3, &proven, "trimmed", &encoding, limit)?.is_some());
        let kept = input(&failed);
        assert!(kept.iter().any(|item| matches!(item, CodexInputItem::Message(m) if m.content.contains("omitted to fit"))));
        assert!(!kept
            .iter()
            .any(|item| matches!(item, CodexInputItem::Message(m) if m.content == steer_text)));
        Ok(())
    }
}
