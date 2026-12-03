//! Assistant text and provider replay items of the folded history.
use super::*;
use grapt_session::{AssistantMessage, CapturedContentItem};

/// What bounds the assistant items one request replays.
pub(super) struct AssistantScope {
    pub(super) ceiling: u64,
    /// The first local execution start of a forked Session.
    pub(super) inherited_before: Option<u64>,
    /// The source head a retained summary covers.
    pub(super) summarized: Option<u64>,
    /// The durable event that replaced the conversation prefix.
    pub(super) rewritten_at: Option<grapt_types::EventSeq>,
}

/// Provider replay admission across every message of one request.
struct ReplayAdmission<'a> {
    scope: &'a AssistantScope,
    calls: &'a [StoredCall],
    reasoning_bytes: usize,
    native_search_calls: HashSet<ToolCallId>,
}

impl DurableContinuation {
    /// Push each message's replayable items below the ceiling. Returns the
    /// hosted search calls their native replay already carries.
    pub(super) fn push_assistant_content(
        &self,
        conversation: &mut Conversation,
        messages: &[AssistantMessage],
        calls: &[StoredCall],
        scope: &AssistantScope,
    ) -> Result<HashSet<ToolCallId>, ContextError> {
        let mut replays = ReplayAdmission {
            scope,
            calls,
            reasoning_bytes: 0,
            native_search_calls: HashSet::new(),
        };
        for message in messages {
            if message.opened_at_seq >= scope.ceiling {
                continue;
            }
            let Some(content) = &message.content else {
                continue;
            };
            for index in 0..content.items().len() {
                self.push_assistant_item(
                    conversation,
                    &mut replays,
                    message,
                    content.items(),
                    index,
                )?;
            }
        }
        Ok(replays.native_search_calls)
    }

    fn push_assistant_item(
        &self,
        conversation: &mut Conversation,
        replays: &mut ReplayAdmission<'_>,
        message: &AssistantMessage,
        items: &[CapturedContentItem],
        index: usize,
    ) -> Result<(), ContextError> {
        let held = &items[index];
        let ceiling = replays.scope.ceiling;
        if self.compatible_reasoning_item(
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
        let text = read_text(
            &self.artifacts,
            held.item.payload(),
            held.disposition,
            "assistant context",
        )?;
        if matches!(held.item.kind(), grapt_types::ContentKind::Opaque) {
            if let Some(replay) = replays.admit(message, position.seq, &text)? {
                conversation.push(position.seq, CodexInputItem::ProviderReplay(replay))?;
            }
            return Ok(());
        }
        if self.native_text_replaces(message, items, index, position.seq, &text)? {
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
        &self,
        message: &AssistantMessage,
        items: &[CapturedContentItem],
        index: usize,
        seq: u64,
        text: &CodexToolText,
    ) -> Result<bool, ContextError> {
        let held = &items[index];
        let Some(next) = items.get(index + 1).filter(|next| {
            matches!(next.item.kind(), grapt_types::ContentKind::Opaque)
                && held.item.ordinal().next() == Some(next.item.ordinal())
                && next
                    .committed
                    .as_ref()
                    .is_some_and(|next| seq.checked_add(1) == Some(next.seq))
        }) else {
            return Ok(false);
        };
        let selection = message
            .selection
            .as_ref()
            .ok_or("provider replay has no durable generating selection")?;
        let native = read_text(
            &self.artifacts,
            next.item.payload(),
            next.disposition,
            "assistant native text",
        )?;
        let replay = grapt_provider::ProviderReplay::restore(
            selection.provider().clone(),
            selection.model().clone(),
            selection.variant().cloned(),
            native.as_str(),
        )
        .map_err(|error| error.to_string())?;
        Ok(replay.anthropic_rendered_text() == Some(text.as_str())
            || replay.gemini_rendered_text() == Some(text.as_str()))
    }
}

impl ReplayAdmission<'_> {
    /// Restore an opaque item's provider replay; `None` when the request
    /// omits it.
    fn admit(
        &mut self,
        message: &AssistantMessage,
        seq: u64,
        text: &CodexToolText,
    ) -> Result<Option<grapt_provider::ProviderReplay>, ContextError> {
        let selection = message
            .selection
            .as_ref()
            .ok_or("provider replay has no durable generating selection")?;
        let replay = grapt_provider::ProviderReplay::restore(
            selection.provider().clone(),
            selection.model().clone(),
            selection.variant().cloned(),
            text.as_str(),
        )
        .map_err(|error| error.to_string())?;
        // Validate even omitted artifacts above; corruption never
        // becomes a silent pass. Leave text and tool exchanges intact.
        if !replay.can_replay_after_prefix_rewrite(
            grapt_types::EventSeq::new(seq),
            self.scope
                .inherited_before
                .and_then(|first| first.checked_sub(1))
                .map(grapt_types::EventSeq::new)
                .max(self.scope.rewritten_at),
        ) {
            return Ok(None);
        }
        if let Some(call) = replay.native_search_call() {
            if !self.calls.iter().any(|held| {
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
        if replay.is_responses_reasoning() {
            if self.scope.summarized.is_some_and(|head| seq <= head) {
                return Ok(None);
            }
            match self.reasoning_bytes.checked_add(replay.byte_len()) {
                Some(next) if next <= MAX_REASONING_REPLAY_BYTES => {
                    self.reasoning_bytes = next;
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(replay))
    }
}
