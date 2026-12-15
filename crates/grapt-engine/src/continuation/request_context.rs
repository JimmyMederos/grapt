//! Rebuild the bounded provider request from durable conversation history.

mod assistant;
mod exchanges;
mod lineage;

use grapt_provider::{
    CodexInputItem, CodexToolText, CompactionTarget, CompatibleReasoningReplay, InputMessage,
    MessageRole, ToolName,
};
use grapt_session::inbox::{ExposedStore, Inbox, PromotedInputKind, PromotedMessage};
use grapt_session::instruction::InstructionUpdate;
use grapt_session::SessionHistoryStore;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::session_event_queries::boundary::PreviewBudget;
use grapt_store::write::EventStore;
use grapt_types::{EventSeq, MessageId, RequestContextIdentity, SessionId, ToolCallId};

use crate::response_order::ResponseOrder;

use super::context_error::{self, push_context, Bound, ContextError};
use super::effort;
use super::mail;
use super::output_recovery;
use super::recovery_reference::{self, RecoveryAnchor, RecoveryReferenceError};
use super::retained;
use super::retained_facts::ToolCallLookup;
use super::retained_users;
use super::rows::{
    context_item_bytes, exceeds_item_bound, StoredCall, StoredOutput, MAX_CONTEXT_BYTES,
    MAX_CONTEXT_ITEMS, MAX_CONTINUATION_ROWS,
};
use super::structural;
use super::unknown_effects;
use super::user_input::{self, UserImageReplay};
use super::user_shell;

#[derive(Debug, Clone)]
pub struct PermissionCall {
    pub input: MessageId,
    pub call: ToolCallId,
    pub tool: ToolName,
}

#[derive(Debug)]
pub struct DurableToolHistory {
    pub permissions: Vec<PermissionCall>,
    pub calls: Vec<StoredCall>,
    pub outputs: Vec<StoredOutput>,
}

/// Read-only continuation settings needed to assemble one request context.
#[derive(Debug, Clone, Copy)]
pub struct RequestContextConfig<'a> {
    pub artifacts: &'a FilesystemArtifactStore,
    pub session: &'a SessionId,
    pub input: &'a MessageId,
    pub redeemer: Option<&'a CompactionTarget>,
    pub compatible_reasoning: CompatibleReasoningReplay,
    pub summary_floor: Option<EventSeq>,
    pub background: Option<&'a str>,
}

impl RequestContextConfig<'_> {
    fn redeems(&self, items: &[grapt_provider::ProviderReplay]) -> bool {
        self.redeemer
            .is_none_or(|target| items.iter().all(|item| item.redeemable_for(target)))
    }

    fn read_from(&self, retained: Option<&retained::RetainedContext>) -> Option<EventSeq> {
        structural::read_from(retained, self.summary_floor)
    }
}

/// Product-owned seams injected into bounded request-context reconstruction.
pub trait RequestContextHost: UserImageReplay {
    fn tool_call_lookup(&self) -> &dyn ToolCallLookup;
    fn require_resolved_effects(
        &self,
        store: &EventStore,
        session: &SessionId,
    ) -> Result<(), ContextError>;
    fn child_parent_session(
        &self,
        store: &EventStore,
        session: &SessionId,
    ) -> Result<Option<SessionId>, ContextError>;
    fn unpreviewed_builtin_tools(&self) -> Vec<&'static str>;
    fn preview_budget<'a>(&self, unpreviewed: &'a [&'static str]) -> Option<PreviewBudget<'a>>;
    fn durable_tool_rows(
        &self,
        store: &EventStore,
        session: &SessionId,
        artifacts: &FilesystemArtifactStore,
        from: Option<EventSeq>,
        until: Option<EventSeq>,
    ) -> Result<DurableToolHistory, ContextError>;
    fn context_call(
        &self,
        call: ToolCallId,
        tool: ToolName,
        arguments: CodexToolText,
        permission_tool: Option<&str>,
    ) -> Result<CodexInputItem, ContextError>;
    fn provider_output(
        &self,
        tool: &ToolName,
        permission: Option<&PermissionCall>,
        call: &StoredCall,
        output: &StoredOutput,
    ) -> Result<CodexInputItem, ContextError>;
    fn recovery_anchor<S: ExposedStore>(
        &self,
        inbox: &Inbox<S>,
        session: &SessionId,
        before: EventSeq,
    ) -> Result<RecoveryAnchor, RecoveryReferenceError>;
    fn epoch_update(&self, update: &InstructionUpdate) -> CodexInputItem;
}

/// The conversation items in their durable positions, with the bytes they
/// charge against the request bound.
#[derive(Default)]
struct Conversation {
    rows: Vec<(u64, CodexInputItem)>,
    bytes: usize,
}

impl Conversation {
    fn push(&mut self, seq: u64, item: CodexInputItem) -> Result<(), ContextError> {
        push_context(&mut self.rows, &mut self.bytes, seq, item)
    }
}

/// The promoted users the request carries, up to and including the current
/// input.
struct UserWindow {
    users: Vec<PromotedMessage>,
    /// The next user's position: a replay at an earlier input must not
    /// acquire a later user's context.
    ceiling: u64,
    current_input: u64,
}

/// The durable history since the read start that the request projects.
struct DurableHistory {
    permissions: Vec<PermissionCall>,
    calls: Vec<StoredCall>,
    outputs: Vec<StoredOutput>,
    messages: Vec<grapt_session::AssistantMessage>,
}

/// What a retained compaction contributes before the conversation.
struct RetainedParts {
    prefix: Vec<CodexInputItem>,
    summary: Option<String>,
    provider: Vec<CodexInputItem>,
    original_users: bool,
}

/// `provider_summaries`: whether a provider compaction may stand for the
/// history it covered. Grapt's own summarizer, which needs text, and a target
/// that cannot redeem it rebuild from that durable history instead.
fn assemble_inner<S: ExposedStore, H: RequestContextHost>(
    config: &RequestContextConfig<'_>,
    host: &H,
    inbox: &Inbox<S>,
    prompt: &str,
    continuation_required: bool,
    until: Option<EventSeq>,
    provider_summaries: bool,
) -> Result<RequestContext, ContextError> {
    host.require_resolved_effects(inbox.store(), config.session)?;
    let retained =
        retained::RetainedContext::load(inbox, config.artifacts, config.session, config.input)?
            .filter(|context| match &context.summary {
                retained::RetainedSummary::Provider(items) => {
                    provider_summaries && config.redeems(items)
                }
                retained::RetainedSummary::Text(_) => true,
            });
    let from = config.read_from(retained.as_ref());
    let window = user_window(config, inbox, retained.as_ref(), from, until, prompt)?;
    refuse_declared_overflow(config, host, inbox, from, until)?;
    let history = durable_history(config, host, inbox, from, until)?;
    let mut conversation = Conversation::default();
    let lineage = lineage::fork_lineage(config, host, inbox)?;
    for user in &window.users {
        conversation.push(user.seq, user_input::input(config.artifacts, user, host)?)?;
    }
    lineage::push_subagent_boundary(
        config,
        &mut conversation,
        &lineage,
        window.ceiling,
        from,
        until,
    )?;
    let scope = assistant::AssistantScope {
        ceiling: window.ceiling,
        inherited_before: lineage.inherited_before,
        // A summary replaces the history it covers, and reasoning from that
        // history no longer continues anything the request carries.
        summarized: retained.as_ref().map(|context| context.source_head.value()),
        rewritten_at: retained.as_ref().map(|context| context.rewritten_at),
    };
    let native_search_calls = assistant::push_assistant_content(
        config,
        &mut conversation,
        &history.messages,
        &history.calls,
        &scope,
    )?;
    let current_exchanges = exchanges::push_tool_exchanges(
        config,
        host,
        inbox,
        &mut conversation,
        &history,
        &window,
        &native_search_calls,
    )?;
    if continuation_required && current_exchanges == 0 && retained.is_none() {
        return Err("continued Step has no complete durable tool exchange".into());
    }
    push_delivered_rows(
        config,
        inbox,
        &mut conversation,
        &history.messages,
        (from, until),
        window.ceiling,
    )?;
    finish(
        config,
        host,
        inbox,
        conversation,
        &history,
        (window, lineage.child_input),
        retained,
    )
}

/// Assemble the request items together with epoch instruction updates,
/// unknown-effect warnings, and any background recovery notice.
pub fn request_with_instructions<S: ExposedStore, H: RequestContextHost>(
    config: &RequestContextConfig<'_>,
    host: &H,
    inbox: &Inbox<S>,
    prompt: &str,
    continuation_required: bool,
    updates: &[InstructionUpdate],
) -> Result<(Vec<CodexInputItem>, Option<RequestContextIdentity>, usize), ContextError> {
    let mut context = assemble(
        config,
        host,
        inbox,
        prompt,
        continuation_required,
        None,
        true,
    )?;
    let mut bytes = context_bytes(&context);
    for update in updates
        .iter()
        .filter(|update| update.seq.value() < context.ceiling)
    {
        push_context(
            &mut context.rows,
            &mut bytes,
            update.seq.value(),
            host.epoch_update(update),
        )?;
    }
    // Unknown effects no output shows (nested, or before the retained cut)
    // still warn the model; see `unknown_effects`.
    let shown = context.rows.iter().map(|(seq, _)| *seq).collect();
    let notices = unknown_effects::notices(inbox.store(), config.session, context.ceiling, &shown)?;
    for (seq, notice) in notices {
        push_context(&mut context.rows, &mut bytes, seq, notice)?;
    }
    let background = config.background.map(|notice| {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: notice.to_owned(),
        })
    });
    if let Some(item) = &background {
        bytes = bytes.saturating_add(context_item_bytes(item));
        if bytes > MAX_CONTEXT_BYTES {
            return Err(ContextError::over_bytes(Bound::Conversation, bytes));
        }
    }
    let items = context.rows.len()
        + context.response_order.boundaries()
        + context.efforts.len()
        + usize::from(context.child_input.is_some())
        + usize::from(background.is_some());
    if exceeds_item_bound(
        items,
        context.prefix.len(),
        context.summary.as_deref(),
        &context.provider,
    ) {
        return Err(ContextError::over_items(
            Bound::Conversation,
            context_error::retained_items(
                items,
                context.prefix.len(),
                context.summary.as_deref(),
                &context.provider,
            ),
        ));
    }
    context.rows.sort_by_key(|(seq, _)| *seq);
    if context.rows.windows(2).any(|rows| rows[0].0 == rows[1].0) {
        return Err("instruction update repeats a conversation position".into());
    }
    let identity = context.identity.clone();
    let current = context.current_input;
    let positioned = context.into_positioned_input();
    let protected_from = positioned
        .iter()
        .position(|(seq, _)| *seq == Some(current))
        .ok_or("current input has no projected durable position")?;
    let turn_end = protected_from
        + 1
        + usize::from(matches!(
            positioned.get(protected_from),
            Some((_, CodexInputItem::EffortUpdate(_)))
        ));
    let mut input: Vec<_> = positioned.into_iter().map(|(_, item)| item).collect();
    input.splice(turn_end..turn_end, background);
    Ok((input, identity, protected_from))
}

fn refuse_declared_overflow<S: ExposedStore, H: RequestContextHost>(
    config: &RequestContextConfig<'_>,
    host: &H,
    inbox: &Inbox<S>,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
) -> Result<(), ContextError> {
    let unpreviewed = host.unpreviewed_builtin_tools();
    let over = structural::declared_bytes_over(
        inbox,
        config.session,
        from,
        until,
        host.preview_budget(&unpreviewed),
    )?;
    match over {
        Some(_) => Err(ContextError::over_bytes(
            Bound::Conversation,
            MAX_CONTEXT_BYTES + 1,
        )),
        None => Ok(()),
    }
}

/// The promoted users through the current input, which must match the
/// prompt being continued.
fn user_window<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    inbox: &Inbox<S>,
    retained: Option<&retained::RetainedContext>,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
    prompt: &str,
) -> Result<UserWindow, ContextError> {
    let mut users = promoted_users(config, inbox, retained, from, until)?;
    include_current_inputs(
        config,
        inbox,
        &mut users,
        retained.map(|context| &context.input),
    )?;
    users.sort_by_key(|user| user.seq);
    let current = users
        .iter()
        .position(|user| &user.input == config.input)
        .ok_or_else(|| "current prompt has no promoted durable input".to_owned())?;
    if users[current].text != prompt {
        return Err("current prompt differs from its durable input".into());
    }
    // A replay at an earlier input must not acquire a later user's context.
    let ceiling = users
        .get(current + 1)
        .map(|user| user.seq)
        .unwrap_or(u64::MAX);
    let current_input = users[current].seq;
    users.truncate(current + 1);
    Ok(UserWindow {
        users,
        ceiling,
        current_input,
    })
}

/// The promoted users of the read window, from the retained cut when a
/// descriptor stands.
fn promoted_users<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    inbox: &Inbox<S>,
    retained: Option<&retained::RetainedContext>,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
) -> Result<Vec<PromotedMessage>, ContextError> {
    match (retained, until) {
        // A summary window starting past the retained cut: the caller
        // chose it within the read bounds, so no descriptor is consulted.
        (_, until) if config.summary_floor.is_some() && from == config.summary_floor => inbox
            .promoted_messages_floor(
                config.session,
                config.summary_floor.unwrap_or_else(|| EventSeq::new(0)),
                until,
                MAX_CONTINUATION_ROWS,
            ),
        (Some(context), Some(until)) => inbox.promoted_messages_window_from(
            config.session,
            context.from,
            &context.generation,
            until,
            MAX_CONTINUATION_ROWS,
        ),
        (Some(context), None) => inbox.promoted_messages_from(
            config.session,
            context.from,
            &context.generation,
            MAX_CONTINUATION_ROWS,
        ),
        (None, Some(until)) => {
            inbox.promoted_messages_window(config.session, until, MAX_CONTINUATION_ROWS)
        }
        (None, None) => inbox.promoted_messages(config.session, MAX_CONTINUATION_ROWS),
    }
    .map_err(ContextError::UserHistoryUnreadable)
}

/// Permissions, calls and terminals since the read start, then the
/// folded assistant history.
fn durable_history<S: ExposedStore, H: RequestContextHost>(
    config: &RequestContextConfig<'_>,
    host: &H,
    inbox: &Inbox<S>,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
) -> Result<DurableHistory, ContextError> {
    let DurableToolHistory {
        permissions,
        calls,
        outputs,
    } = host.durable_tool_rows(inbox.store(), config.session, config.artifacts, from, until)?;
    let reader = SessionHistoryStore::over(inbox.store());
    let history = match (from, until) {
        (Some(from), Some(until)) => reader.fold_window_from(config.session, from, until),
        (Some(from), None) => reader.fold_from(config.session, from),
        (None, Some(until)) => reader.fold_window(config.session, until),
        (None, None) => reader.fold(config.session),
    }
    .map_err(ContextError::AssistantHistoryUnreadable)?;
    let messages = history.messages()?;
    Ok(DurableHistory {
        permissions,
        calls,
        outputs,
        messages,
    })
}

/// Mail, presented operation mail, output recovery notices and direct
/// shell commands below the ceiling.
fn push_delivered_rows<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    inbox: &Inbox<S>,
    conversation: &mut Conversation,
    messages: &[grapt_session::AssistantMessage],
    (from, until): (Option<EventSeq>, Option<EventSeq>),
    ceiling: u64,
) -> Result<(), ContextError> {
    for (seq, item) in mail::rows(inbox.store(), config.session, from, until, ceiling)? {
        conversation.push(seq, item)?;
    }
    for (seq, content) in grapt_session::inbox::operation_mail::presented_rows_classified(
        inbox.store(),
        config.session,
        from,
        until,
        ceiling,
        None,
    )? {
        conversation.push(
            seq,
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content,
            }),
        )?;
    }
    for (seq, item) in output_recovery::rows(inbox, config.session, messages, from, ceiling)? {
        conversation.push(seq, item)?;
    }
    let connection = inbox.store().connection();
    for (seq, item) in user_shell::rows(connection, config.session, from, until, ceiling)
        .map_err(|error| ContextError::from(error.to_string()))?
    {
        conversation.push(seq, item)?;
    }
    Ok(())
}

/// Order the conversation, apply the request bounds and attach what the
/// retained compaction contributes.
fn finish<S: ExposedStore, H: RequestContextHost>(
    config: &RequestContextConfig<'_>,
    host: &H,
    inbox: &Inbox<S>,
    conversation: Conversation,
    history: &DurableHistory,
    (window, child_input): (UserWindow, Option<u64>),
    retained: Option<retained::RetainedContext>,
) -> Result<RequestContext, ContextError> {
    let Conversation {
        mut rows,
        mut bytes,
    } = conversation;
    rows.sort_by_key(|(seq, _)| *seq);
    if rows.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err("two conversation items claim the same durable sequence".into());
    }
    let efforts = effort::updates(
        &window.users,
        &history.messages,
        window.ceiling,
        config.redeemer,
    );
    bytes = bytes.saturating_add(
        efforts
            .values()
            .map(|value| value.as_str().len())
            .sum::<usize>(),
    );
    if bytes > MAX_CONTEXT_BYTES {
        return Err(ContextError::over_bytes(Bound::Conversation, bytes));
    }
    let response_order =
        ResponseOrder::prepare(&rows, &history.messages, &history.calls.as_slice())
            .map_err(|error| error.to_string())?;
    let grouped = rows
        .len()
        .saturating_add(response_order.boundaries())
        .saturating_add(usize::from(child_input.is_some()));
    if grouped > MAX_CONTEXT_ITEMS {
        return Err(ContextError::over_items(Bound::ResponseGroups, grouped));
    }
    if grouped.saturating_add(efforts.len()) > MAX_CONTEXT_ITEMS {
        return Err(ContextError::over_items(
            Bound::Conversation,
            grouped.saturating_add(efforts.len()),
        ));
    }
    let identity = retained.as_ref().map(|retained| retained.identity.clone());
    let parts = retained_parts(
        config,
        host,
        inbox,
        retained,
        bytes,
        grouped.saturating_add(efforts.len()),
    )?;
    Ok(RequestContext {
        current_input: window.current_input,
        child_input: child_input.filter(|input| window.users.iter().any(|user| user.seq == *input)),
        ceiling: window.ceiling,
        rows,
        response_order,
        efforts,
        summary: parts.summary,
        original_users: parts.original_users,
        provider: parts.provider,
        identity,
        prefix: parts.prefix,
    })
}

/// The retained prefix, recovery reference and summary, checked to fit
/// beside a conversation of `bytes` and `items`.
fn retained_parts<S: ExposedStore, H: RequestContextHost>(
    config: &RequestContextConfig<'_>,
    host: &H,
    inbox: &Inbox<S>,
    retained: Option<retained::RetainedContext>,
    bytes: usize,
    items: usize,
) -> Result<RetainedParts, ContextError> {
    let mut prefix = match &retained {
        Some(retained) => retained_users::prefix(
            inbox,
            config.artifacts,
            host.tool_call_lookup(),
            host,
            (config.session, &retained.input),
            retained.from,
            retained.original_users,
        )?,
        None => Vec::new(),
    };
    if let Some(retained) = &retained {
        let anchor = host.recovery_anchor(inbox, config.session, retained.from)?;
        prefix.push(recovery_reference::item(
            config.session,
            &retained.compaction,
            retained.from,
            retained.source_head,
            &anchor,
        ));
    }
    let original_users = retained
        .as_ref()
        .is_some_and(|retained| retained.original_users);
    let (summary, provider) = match retained.map(|retained| retained.summary) {
        Some(retained::RetainedSummary::Text(text)) => (Some(text), Vec::new()),
        Some(retained::RetainedSummary::Provider(items)) => (
            None,
            items
                .into_iter()
                .map(CodexInputItem::ProviderReplay)
                .collect(),
        ),
        None => (None, Vec::new()),
    };
    if summary.is_some() || !provider.is_empty() {
        context_error::retained_fit(
            bytes,
            items,
            &prefix,
            summary.as_deref(),
            &provider,
            original_users,
        )?;
    }
    Ok(RetainedParts {
        prefix,
        summary,
        provider,
        original_users,
    })
}

/// Keep the compaction's original input and the current input exact in
/// their durable positions, even when the retained cut precedes them.
fn include_current_inputs<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    inbox: &Inbox<S>,
    users: &mut Vec<PromotedMessage>,
    retained_input: Option<&MessageId>,
) -> Result<(), ContextError> {
    for input in retained_input
        .into_iter()
        .chain(std::iter::once(config.input))
    {
        if !users.iter().any(|user| &user.input == input) {
            let current = inbox.promoted_input(config.session, input)?;
            users.push(PromotedMessage {
                input: input.clone(),
                kind: PromotedInputKind::User,
                text: current.text,
                description: None,
                metadata: None,
                seq: current.seq,
            });
        }
    }
    Ok(())
}

fn user_input_item(item: &CodexInputItem) -> bool {
    matches!(item, CodexInputItem::Message(message) if message.role == MessageRole::User)
        || matches!(item, CodexInputItem::ImageUser { .. })
}

fn context_bytes(context: &RequestContext) -> usize {
    context
        .rows
        .iter()
        .map(|(_, item)| context_item_bytes(item))
        .sum::<usize>()
        .saturating_add(
            context
                .efforts
                .values()
                .map(|value| value.as_str().len())
                .sum::<usize>(),
        )
        .saturating_add(context.prefix.iter().map(context_item_bytes).sum::<usize>())
        .saturating_add(context.summary.as_deref().map_or(0, |summary| {
            retained_users::labelled_summary(summary, context.original_users).len()
        }))
        .saturating_add(
            context
                .provider
                .iter()
                .map(context_item_bytes)
                .sum::<usize>(),
        )
}

#[cfg(feature = "testkit")]
pub use lineage::{RequestContext, MAX_REASONING_REPLAY_BYTES};
#[cfg(not(feature = "testkit"))]
pub(crate) use lineage::{RequestContext, MAX_REASONING_REPLAY_BYTES};

#[cfg(feature = "testkit")]
pub fn assemble<S: ExposedStore, H: RequestContextHost>(
    config: &RequestContextConfig<'_>,
    host: &H,
    inbox: &Inbox<S>,
    prompt: &str,
    continuation_required: bool,
    until: Option<EventSeq>,
    provider_summaries: bool,
) -> Result<RequestContext, ContextError> {
    assemble_inner(
        config,
        host,
        inbox,
        prompt,
        continuation_required,
        until,
        provider_summaries,
    )
}

#[cfg(not(feature = "testkit"))]
pub(crate) fn assemble<S: ExposedStore, H: RequestContextHost>(
    config: &RequestContextConfig<'_>,
    host: &H,
    inbox: &Inbox<S>,
    prompt: &str,
    continuation_required: bool,
    until: Option<EventSeq>,
    provider_summaries: bool,
) -> Result<RequestContext, ContextError> {
    assemble_inner(
        config,
        host,
        inbox,
        prompt,
        continuation_required,
        until,
        provider_summaries,
    )
}
