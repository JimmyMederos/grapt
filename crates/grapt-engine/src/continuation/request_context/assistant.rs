//! Assistant text and provider replay items of the folded history.

use std::collections::{HashMap, HashSet};

use grapt_provider::{CodexInputItem, CodexToolText, InputMessage, MessageRole, ProviderReplay};
use grapt_session::{AssistantMessage, CapturedContentItem};
use grapt_types::{EventSeq, ToolCallId};

use super::{Conversation, RequestContextConfig};
use crate::continuation::artifact_reads;
use crate::continuation::compatible_reasoning;
use crate::continuation::context_error::ContextError;
use crate::continuation::rows::{
    ReasoningOmission, StoredCall, StoredToolProjection, MAX_REASONING_REPLAY_BYTES,
};

/// What bounds the assistant items one request replays.
pub(super) struct AssistantScope {
    pub(super) ceiling: u64,
    /// The first local execution start of a forked Session.
    pub(super) inherited_before: Option<u64>,
    /// The source head a retained summary covers.
    pub(super) summarized: Option<u64>,
    /// The durable event that replaced the conversation prefix.
    pub(super) rewritten_at: Option<EventSeq>,
    /// Exclusive upper bound of the verbatim preserved leading prefix, if any.
    pub(super) preserved_prefix_until: Option<EventSeq>,
}

/// Provider replay admission across every message of one request.
struct ReplayAdmission<'a> {
    scope: &'a AssistantScope,
    target: Option<&'a grapt_provider::CompactionTarget>,
    calls: HashMap<u64, &'a StoredCall>,
    projections: &'a HashMap<ToolCallId, StoredToolProjection>,
    builtin_tools: &'a [&'static str],
    reasoning_bytes: &'a mut usize,
    reasoning_omitted: Option<ReasoningOmission>,
    native_search_calls: HashSet<ToolCallId>,
}

/// Result of projecting assistant content across one segment.
pub(super) struct AssistantProjection {
    pub(super) native_search_calls: HashSet<ToolCallId>,
    pub(super) reasoning_omitted: Option<ReasoningOmission>,
}

/// Push each message's replayable items below the ceiling, sharing a single
/// `reasoning_bytes` allowance across preserved and post-compaction segments.
pub(super) fn push_assistant_content(
    config: &RequestContextConfig<'_>,
    conversation: &mut Conversation,
    history: &super::exchanges::DurableHistory,
    builtin_tools: &[&'static str],
    scope: &AssistantScope,
    reasoning_bytes: &mut usize,
) -> Result<AssistantProjection, ContextError> {
    let mut replays = ReplayAdmission {
        scope,
        target: config.redeemer,
        calls: history.calls.iter().map(|call| (call.seq, call)).collect(),
        projections: &history.projections,
        builtin_tools,
        reasoning_bytes,
        reasoning_omitted: None,
        native_search_calls: HashSet::new(),
    };
    for message in &history.messages {
        if message.opened_at_seq >= scope.ceiling {
            continue;
        }
        let Some(content) = &message.content else {
            continue;
        };
        for index in 0..content.items().len() {
            push_assistant_item(
                config,
                conversation,
                &mut replays,
                message,
                content.items(),
                index,
            )?;
        }
    }
    Ok(AssistantProjection {
        native_search_calls: replays.native_search_calls,
        reasoning_omitted: replays.reasoning_omitted,
    })
}

fn push_assistant_item(
    config: &RequestContextConfig<'_>,
    conversation: &mut Conversation,
    replays: &mut ReplayAdmission<'_>,
    message: &AssistantMessage,
    items: &[CapturedContentItem],
    index: usize,
) -> Result<(), ContextError> {
    let held = &items[index];
    let ceiling = replays.scope.ceiling;
    if compatible_reasoning::compatible_reasoning_item(
        (config.compatible_reasoning, config.redeemer),
        config.artifacts,
        message,
        held,
        ceiling,
        &mut conversation.rows,
        &mut conversation.bytes,
    )? {
        return Ok(());
    }
    // Reasoning carries provider-specific continuation semantics;
    // do not relabel it as visible assistant text. Tool items use
    // their typed call/result projection below.
    if !matches!(
        held.item.kind(),
        grapt_types::ContentKind::Text | grapt_types::ContentKind::Opaque
    ) {
        return Ok(());
    }
    let position = held
        .committed
        .as_ref()
        .ok_or_else(|| "assistant content has no durable position".to_owned())?;
    if position.seq >= ceiling {
        return Ok(());
    }
    let text = artifact_reads::read_text(
        config.artifacts,
        held.item.payload(),
        held.disposition,
        "assistant context",
    )?;
    if matches!(held.item.kind(), grapt_types::ContentKind::Opaque) {
        if let Some(mut replay) = replays.admit(message, position.seq, &text)? {
            let captured_call = index
                .checked_sub(1)
                .and_then(|previous| items.get(previous))
                .filter(|item| adjacent(item, held))
                .and_then(|item| item.committed.as_ref())
                .and_then(|position| replays.calls.get(&position.seq))
                .filter(|call| call.message == message.message);
            if replay.is_gemini_function_call() {
                if let Some(call) = captured_call
                    .filter(|call| call.execution != grapt_types::ToolExecution::ProviderHosted)
                {
                    if let Some(canonical_tool) = &call.tool {
                        let origin = replays.projections.get(&call.call).map(|proj| {
                            crate::tool_lens::OriginProjection {
                                lens: proj.lens,
                                wire_tool: &proj.wire_tool,
                                canonical: &proj.canonical,
                            }
                        });
                        let disposition = crate::tool_lens::replay_disposition(
                            origin,
                            canonical_tool,
                            config.active_lens,
                            replays.builtin_tools,
                        );
                        if !matches!(
                            disposition,
                            crate::tool_lens::ReplayDisposition::Verbatim { .. }
                        ) {
                            return Ok(());
                        }
                    }
                }
            }
            replay.reconcile_gemini_call(captured_call.map(|call| &call.call))?;
            conversation.push(position.seq, CodexInputItem::ProviderReplay(replay))?;
        }
        return Ok(());
    }
    if native_text_replaces(config, message, items, index, &text)? {
        return Ok(());
    }
    conversation.push(
        position.seq,
        CodexInputItem::Message(InputMessage {
            role: MessageRole::Assistant,
            content: text.as_str().to_owned(),
        }),
    )
}

/// append_finished captures text and native replay atomically as
/// consecutive events. Only the immediately following item can replace
/// this exact rendered text; equal text elsewhere in the message is
/// independent conversation content.
fn native_text_replaces(
    config: &RequestContextConfig<'_>,
    message: &AssistantMessage,
    items: &[CapturedContentItem],
    index: usize,
    text: &CodexToolText,
) -> Result<bool, ContextError> {
    let held = &items[index];
    let Some(next) = items.get(index + 1).filter(|next| {
        matches!(next.item.kind(), grapt_types::ContentKind::Opaque) && adjacent(held, next)
    }) else {
        return Ok(false);
    };
    let selection = message
        .selection
        .as_ref()
        .ok_or("provider replay has no durable generating selection")?;
    let native = artifact_reads::read_text(
        config.artifacts,
        next.item.payload(),
        next.disposition,
        "assistant native text",
    )?;
    let replay = ProviderReplay::restore(
        selection.provider().clone(),
        selection.model().clone(),
        selection.variant().cloned(),
        native.as_str(),
    )?;
    Ok(replay.anthropic_rendered_text() == Some(text.as_str())
        || replay.gemini_rendered_text() == Some(text.as_str()))
}

fn adjacent(first: &CapturedContentItem, second: &CapturedContentItem) -> bool {
    first.item.ordinal().next() == Some(second.item.ordinal())
        && first
            .committed
            .as_ref()
            .zip(second.committed.as_ref())
            .is_some_and(|(first, second)| first.seq.checked_add(1) == Some(second.seq))
}

impl ReplayAdmission<'_> {
    /// Restore an opaque item's provider replay; `None` when the request
    /// omits it.
    fn admit(
        &mut self,
        message: &AssistantMessage,
        seq: u64,
        text: &CodexToolText,
    ) -> Result<Option<ProviderReplay>, ContextError> {
        let selection = message
            .selection
            .as_ref()
            .ok_or("provider replay has no durable generating selection")?;
        let replay = ProviderReplay::restore(
            selection.provider().clone(),
            selection.model().clone(),
            selection.variant().cloned(),
            text.as_str(),
        )?;
        // Validate even omitted artifacts above; corruption never
        // becomes a silent pass. Leave text and tool exchanges intact.
        // Fork invalidation always drops inherited thinking before local
        // execution started; compaction rewrite preserves thinking strictly
        // inside the verbatim preserved leading prefix `[0..preserved_prefix_until)`.
        let fork_rewrite = self
            .scope
            .inherited_before
            .and_then(|first| first.checked_sub(1))
            .map(EventSeq::new);
        if !replay.can_replay_after_prefix_rewrite(EventSeq::new(seq), fork_rewrite) {
            return Ok(None);
        }
        if !replay.can_replay_after_prefix_rewrite_preserving(
            EventSeq::new(seq),
            self.scope.rewritten_at,
            self.scope.preserved_prefix_until,
        ) {
            return Ok(None);
        }
        if let Some(call) = replay.native_search_call() {
            if !self.calls.values().any(|held| {
                held.call == *call
                    && held.execution == grapt_types::ToolExecution::ProviderHosted
                    && held
                        .tool
                        .as_ref()
                        .is_some_and(|tool| tool.as_str() == "web_search")
            }) || !self.native_search_calls.insert(call.clone())
            {
                return Err("native search replay has no unique hosted call".into());
            }
        }
        let in_preserved_prefix = self
            .scope
            .preserved_prefix_until
            .is_some_and(|until| seq < until.value());
        if replay.is_responses_reasoning() {
            if !in_preserved_prefix && self.scope.summarized.is_some_and(|head| seq <= head) {
                return Ok(None);
            }
            // Send drops an item this target did not produce (another account,
            // protocol, endpoint, model or effort), so it neither takes room
            // here nor is missed.
            if self
                .target
                .is_some_and(|target| !replay.reasoning_replays_to(target))
            {
                return Ok(None);
            }
            match self.reasoning_bytes.checked_add(replay.byte_len()) {
                Some(next) if next <= MAX_REASONING_REPLAY_BYTES => {
                    *self.reasoning_bytes = next;
                }
                _ => {
                    ReasoningOmission::add(&mut self.reasoning_omitted, replay.byte_len());
                    return Ok(None);
                }
            }
        }
        Ok(Some(replay))
    }
}
