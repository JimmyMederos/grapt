//! Rebuild the bounded provider request from durable conversation history.

mod assistant;
mod exchanges;
mod lineage;
pub use lineage::PlannedHistoryIndices;

use grapt_provider::{
    CodexInputItem, CompactionTarget, CompatibleReasoningReplay, InputMessage, MessageRole,
};
use grapt_session::inbox::{ExposedStore, Inbox, PromotedInputKind, PromotedMessage};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{EventSeq, MessageId, RequestContextIdentity, SessionId};

use crate::response_order::ResponseOrder;

use super::context_error::{self, push_context, Bound, ContextError};
use super::effort;
use super::mail;
use super::orphaned_effects;
use super::output_recovery;
use super::recovery_reference;
use super::retained;
use super::retained_users;
use super::rows::{
    context_item_bytes, exceeds_item_bound, MAX_CONTEXT_BYTES, MAX_CONTEXT_ITEMS,
    MAX_CONTINUATION_ROWS,
};
pub use super::rows::{DurableToolHistory, PermissionCall};
use super::shell_preview;
use super::structural;
use super::tool_outputs::ToolOutputFormatHost;
use super::unknown_effects;
use super::user_input;
use super::user_shell;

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
    /// What the original inputs retained beside a summary carry.
    pub retained_users: retained_users::RetainedBudget,
    /// Active ToolLens pin and vocabulary governing wire tool-call replay.
    pub active_lens: Option<&'a crate::tool_lens::ActiveReplayLens>,
    /// Optional closed-enum zero-network diagnostic counters for replay events.
    pub lens_diagnostics: Option<&'a crate::tool_lens::LensDiagnostics>,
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

/// The conversation items in their durable positions, with the bytes they
/// charge against the request bound.
#[derive(Default)]
struct Conversation {
    rows: Vec<(u64, CodexInputItem)>,
    bytes: usize,
    /// The positions of the presented agent mail among `rows`.
    mail: std::collections::BTreeSet<u64>,
    /// The position of each tool exchange among `rows` that another lens
    /// made, and the position of its call.
    recorded: std::collections::BTreeMap<u64, u64>,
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
    trimmable_failed_users: std::collections::BTreeSet<u64>,
    /// The failed earlier users a notice naming `read_history` stands for.
    omitted_failed_users: std::collections::BTreeSet<u64>,
}

/// What a retained compaction contributes before the conversation.
struct RetainedParts {
    prefix: Vec<CodexInputItem>,
    shortened: std::collections::BTreeSet<usize>,
    /// How many leading items of `prefix` are durable user inputs.
    users: usize,
    /// The recovery reference and optional verified evidence indices in `prefix`.
    reference: (Option<usize>, Option<usize>),
    summary: Option<String>,
    provider: Vec<CodexInputItem>,
    original_users: bool,
}

/// `provider_summaries`: whether a provider compaction may stand for the
/// history it covered. Grapt's own summarizer, which needs text, and a target
/// that cannot redeem it rebuild from that durable history instead.
fn assemble_inner<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    prompt: &str,
    continuation_required: bool,
    until: Option<EventSeq>,
    provider_summaries: bool,
) -> Result<RequestContext, ContextError> {
    orphaned_effects::require_resolved_effects(inbox.store(), config.session)
        .map_err(|error| error.to_string())?;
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
    let history = exchanges::durable_history(config, host, inbox, from, until)?;
    let mut conversation = Conversation::default();
    let lineage = lineage::fork_lineage(config, inbox)?;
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
        &history.projections,
        host.builtin_tools(),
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
pub fn request_with_instructions<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    prompt: &str,
    continuation_required: bool,
    updates: &[(EventSeq, CodexInputItem)],
) -> Result<(Vec<CodexInputItem>, Option<RequestContextIdentity>, usize), ContextError> {
    let (input, identity, protected_from, _, _) = request_with_instructions_recovery(
        config,
        host,
        inbox,
        prompt,
        continuation_required,
        updates,
    )?;
    Ok((input, identity, protected_from))
}

/// Assemble the request items together with epoch instruction updates,
/// unknown-effect warnings, background recovery notice, the exact
/// indices of proven failed historical user inputs eligible for last-resort
/// trim replacement, and the items among them that are not durable
/// conversation rows (the instruction and effort updates and notices), which
/// any request rebuilt from a compaction carries again.
pub type PlannedRecoveryContext = (
    Vec<CodexInputItem>,
    Option<RequestContextIdentity>,
    usize,
    PlannedHistoryIndices,
    Vec<CodexInputItem>,
);

pub fn request_with_instructions_recovery<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    prompt: &str,
    continuation_required: bool,
    updates: &[(EventSeq, CodexInputItem)],
) -> Result<PlannedRecoveryContext, ContextError> {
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
    let mut overlay = Vec::new();
    for (seq, item) in updates
        .iter()
        .filter(|(seq, _)| seq.value() < context.ceiling)
    {
        push_context(&mut context.rows, &mut bytes, seq.value(), item.clone())?;
        overlay.push(item.clone());
    }
    // Unknown effects no output shows (nested, or before the retained cut)
    // still warn the model; pre-compaction unknown effects are already
    // consolidated into at most one bounded uncertainty notice in `prefix`.
    // Keep their seq numbers apart from generic `overlay` so pre-commit
    // rebuilds filter out notices that a new cut consolidates into `prefix`.
    let shown = context.rows.iter().map(|(seq, _)| *seq).collect();
    let notices = unknown_effects::notices(inbox.store(), config.session, context.ceiling, &shown)?;
    let mut unknown_notices = Vec::new();
    for (seq, notice) in notices {
        if context
            .consolidated_unknown_before
            .is_some_and(|cut| seq < cut)
        {
            continue;
        }
        unknown_notices.push((seq, notice.clone()));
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
    let (positioned, protected_from, mut indices) = context.into_marked_input();
    indices.unknown_notices = unknown_notices;
    let protected_from = protected_from.ok_or("current input has no projected durable position")?;
    let turn_end = protected_from
        + 1
        + usize::from(matches!(
            positioned.get(protected_from),
            Some((_, CodexInputItem::EffortUpdate(_)))
        ));
    let mut input: Vec<_> = positioned.into_iter().map(|(_, item)| item).collect();
    overlay.extend(effort::surviving(&input, turn_end));
    overlay.extend(background.iter().cloned());
    // Background goes in at `turn_end`, after any mail before it.
    let shift = background.iter().count();
    input.splice(turn_end..turn_end, background);
    for moved in [&mut indices.mail, &mut indices.recorded] {
        *moved = (std::mem::take(moved).into_iter())
            .map(|index| index + usize::from(index >= turn_end) * shift)
            .collect();
    }
    Ok((input, identity, protected_from, indices, overlay))
}

fn refuse_declared_overflow<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
) -> Result<(), ContextError> {
    let unpreviewed = shell_preview::unpreviewed_builtin_tools(host.builtin_tools());
    let over = structural::declared_bytes_over(
        inbox,
        config.session,
        from,
        until,
        Some(shell_preview::preview_budget(&unpreviewed)),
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
    use user_input::FailedInputDisposition::{Keep, Omitted, TrimmableOnOverflow};
    let mut trimmable_failed_users = std::collections::BTreeSet::new();
    let mut omitted_failed_users = std::collections::BTreeSet::new();
    for user in &mut users {
        let (artifacts, session) = (config.artifacts, config.session);
        match user_input::omit_failed_input(inbox, artifacts, session, config.input, user)? {
            TrimmableOnOverflow => trimmable_failed_users.insert(user.seq),
            Omitted => omitted_failed_users.insert(user.seq),
            Keep => false,
        };
    }
    Ok(UserWindow {
        users,
        ceiling,
        current_input,
        trimmable_failed_users,
        omitted_failed_users,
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
        conversation.mail.insert(seq);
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
fn finish<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    conversation: Conversation,
    history: &exchanges::DurableHistory,
    (window, child_input): (UserWindow, Option<u64>),
    retained: Option<retained::RetainedContext>,
) -> Result<RequestContext, ContextError> {
    let Conversation {
        mut rows,
        mut bytes,
        mail,
        recorded,
    } = conversation;
    rows.sort_by_key(|(seq, _)| *seq);
    if rows.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err("two conversation items claim the same durable sequence".into());
    }
    let mut response_order = ResponseOrder::prepare(
        &rows,
        &history.messages,
        &history.calls.as_slice(),
        &recorded,
    )
    .map_err(|error| error.to_string())?;
    let stranded = response_order.take_stranded_reasoning(&rows);
    rows.retain(|(seq, item)| {
        let kept = !stranded.contains(seq);
        if !kept {
            bytes = bytes.saturating_sub(context_item_bytes(item));
        }
        kept
    });
    let projected_messages: Vec<_> = history
        .messages
        .iter()
        .filter(|message| response_order.contains_message(message))
        .cloned()
        .collect();
    let efforts = effort::updates(
        &window.users,
        &projected_messages,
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
    let consolidated_unknown_before = retained.as_ref().map(|retained| retained.from.value());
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
        retained_users: parts.users,
        trimmable_failed_users: window.trimmable_failed_users,
        omitted_failed_users: window.omitted_failed_users,
        shortened_retained_users: parts.shortened,
        reference: parts.reference.0,
        verified_evidence: parts.reference.1,
        mail,
        first_user: window
            .users
            .iter()
            .find(|user| user.kind == PromotedInputKind::User)
            .map(|user| user.seq)
            .filter(|seq| *seq != window.current_input),
        consolidated_unknown_before,
    })
}

/// The retained prefix, recovery reference and summary, checked to fit
/// beside a conversation of `bytes` and `items`.
fn retained_parts<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    retained: Option<retained::RetainedContext>,
    bytes: usize,
    items: usize,
) -> Result<RetainedParts, ContextError> {
    let (mut prefix, shortened, users, _) = match &retained {
        Some(retained) => retained_users::prefix_marked(
            inbox,
            config.artifacts,
            host,
            (config.session, &retained.input),
            retained.from,
            retained_users::PrefixPolicy {
                original_users: retained.original_users,
                omit_tool_ledger: retained.omit_tool_ledger,
            },
            config.retained_users,
        )?,
        None => (Vec::new(), std::collections::BTreeSet::new(), 0, None),
    };
    let (mut reference, mut verified_evidence) = (None, None);
    if let Some(retained) = &retained {
        reference = Some(prefix.len());
        let anchor = recovery_reference::anchor(inbox, config.session, retained.from)?;
        prefix.push(recovery_reference::item(
            config.session,
            &retained.compaction,
            (retained.from, retained.source_head),
            &anchor,
            config.retained_users.history_tool(),
        ));
        if let Some(evidence) = &retained.verified_evidence {
            verified_evidence = Some(prefix.len());
            prefix.push(evidence.as_input_item());
        }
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
        shortened,
        users,
        reference: (reference, verified_evidence),
        summary,
        provider,
        original_users,
    })
}

/// Keep the compaction's original input and the current input in their
/// durable positions, even when the retained cut precedes them. The current
/// input stays exact; an earlier one whose turn failed unanswered and is too
/// large to resend is then named by its notice instead.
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
                metadata: current.metadata,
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
    let sum = |items: &[CodexInputItem]| items.iter().map(context_item_bytes).sum::<usize>();
    context
        .rows
        .iter()
        .map(|(_, i)| context_item_bytes(i))
        .sum::<usize>()
        .saturating_add(context.efforts.values().map(|v| v.as_str().len()).sum())
        .saturating_add(sum(&context.prefix))
        .saturating_add(context.summary.as_deref().map_or(0, |s| {
            retained_users::labelled_summary(s, context.original_users).len()
        }))
        .saturating_add(sum(&context.provider))
}

#[cfg(feature = "testkit")]
pub use lineage::{RequestContext, MAX_REASONING_REPLAY_BYTES};
#[cfg(not(feature = "testkit"))]
pub(crate) use lineage::{RequestContext, MAX_REASONING_REPLAY_BYTES};

#[cfg(feature = "testkit")]
pub fn assemble<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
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
pub(crate) fn assemble<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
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
