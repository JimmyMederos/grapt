//! Rebuild the bounded provider request from durable conversation history.

mod assistant;
mod exchanges;
mod lineage;
mod preserved;
mod retained_parts;
mod segment;
pub mod turn_context;
pub use crate::continuation::rows::ReasoningOmission;
pub use lineage::{PlannedHistoryIndices, PreservedPrefixContext};
use retained_parts::{retained_parts, RetainedParts};
use segment::{Kind, Projected, Segment};

use grapt_provider::{
    CodexInputItem, CompactionTarget, CompatibleReasoningReplay, InputMessage, MessageRole,
};
use grapt_session::inbox::{ExposedStore, Inbox, PromotedInputKind, PromotedMessage};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{EventSeq, MessageId, RequestContextIdentity, SessionId};

use super::context_error::{self, push_context, Bound, ContextError};
use super::effort;
use super::orphaned_effects;
use super::retained;
use super::retained_users;
use super::rows::{context_item_sizes, exceeds_item_bound, ContextBytes, MAX_CONTINUATION_ROWS};
pub use super::rows::{DurableToolHistory, PermissionCall};
use super::structural;
use super::tool_outputs::ToolOutputFormatHost;
use super::user_input;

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
    bytes: ContextBytes,
    /// The positions of the presented agent mail among `rows`.
    mail: std::collections::BTreeSet<u64>,
    /// The position of each tool exchange among `rows` that another lens
    /// made, and the position of its call.
    recorded: std::collections::BTreeMap<u64, u64>,
    unknown_effects: std::collections::BTreeSet<u64>,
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

/// `provider_summaries`: whether a provider compaction may stand for the
/// history it covered. Grapt's own summarizer, which needs text, and a target
/// that cannot redeem it rebuild from that durable history instead.
fn assemble_inner<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    prompt: &str,
    until: Option<EventSeq>,
    (continuation_required, provider_summaries, allow_preserved): (bool, bool, bool),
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
    let mut window = user_window(config, inbox, retained.as_ref(), from, until, prompt)?;
    let tail = Segment::load(
        config,
        host,
        inbox,
        from,
        until,
        Kind::Tail {
            retained: retained.as_ref(),
            continuation_required,
        },
    )?;
    let lineage = lineage::fork_lineage(config, inbox)?;
    let mut reasoning_bytes = 0usize;
    let preserved = preserved::assemble_if_present(
        config,
        host,
        inbox,
        retained.as_ref().filter(|_| allow_preserved),
        &lineage,
        &mut window,
        &mut reasoning_bytes,
    )?;
    let preserved_used_reasoning = preserved.is_some() && reasoning_bytes > 0;
    let projected = tail.project(config, host, inbox, &window, &lineage, &mut reasoning_bytes)?;
    let reasoning_capped = projected.reasoning_omitted.is_some();
    let result = finish(
        config,
        host,
        inbox,
        projected,
        (window, lineage.child_input),
        (retained, preserved),
    )?;
    if allow_preserved
        && preserved_used_reasoning
        && result.preserved.until.is_none()
        && reasoning_capped
    {
        return assemble_inner(
            config,
            host,
            inbox,
            prompt,
            until,
            (continuation_required, provider_summaries, false),
        );
    }
    Ok(result)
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
    let mut bytes = preserved::context_bytes(&context);
    let preserved::MergedOverlays {
        mut overlay,
        unknown_notices,
    } = preserved::merge_overlays(config, inbox, &mut context, &mut bytes, updates)?;
    let background = config.background.map(|notice| {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: notice.to_owned(),
        })
    });
    if let Some(item) = &background {
        bytes = bytes.saturating_add(context_item_sizes(item));
        context_error::check_bytes(Bound::Conversation, bytes)?;
    }
    let boundary_start = usize::from(
        crate::continuation::prefix_preservation::boundary_needs_response_start(
            context.preserved.until.is_some(),
            &context.prefix,
            context.summary.is_some(),
        ),
    );
    let items = context.preserved.rows.len()
        + context.preserved.response_order.boundaries()
        + context.preserved.efforts.len()
        + boundary_start
        + context.rows.len()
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
    if repeats_position(&context.rows) {
        return Err("instruction update repeats a conversation position".into());
    }
    let identity = context.identity.clone();
    let (current, ceiling, until) = (
        context.current_input,
        context.ceiling,
        context.preserved.until,
    );
    let (positioned, protected_from, mut indices) = context.into_marked_input();
    indices.turns = turn_context::Positions::new(
        current,
        ceiling,
        bytes,
        &positioned,
        indices.preserved_prefix_items,
        until,
    );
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
    for moved in [
        &mut indices.mail,
        &mut indices.recorded,
        &mut indices.unknown_effects,
    ] {
        *moved = (std::mem::take(moved).into_iter())
            .map(|index| index + usize::from(index >= turn_end) * shift)
            .collect();
    }
    Ok((input, identity, protected_from, indices, overlay))
}

/// Whether two sorted rows claim one position. Only an update's runtime facts
/// may share one, with the instructions of that same update before them.
fn repeats_position(rows: &[(u64, CodexInputItem)]) -> bool {
    let role = |item: &CodexInputItem| match item {
        CodexInputItem::Message(message) => Some(message.role),
        _ => None,
    };
    rows.windows(2).any(|rows| {
        rows[0].0 == rows[1].0
            && (role(&rows[0].1), role(&rows[1].1))
                != (Some(MessageRole::System), Some(MessageRole::RuntimeContext))
    })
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
    UserWindow::project(config, inbox, users, ceiling, current_input)
}

impl UserWindow {
    fn project<S: ExposedStore>(
        config: &RequestContextConfig<'_>,
        inbox: &Inbox<S>,
        mut users: Vec<PromotedMessage>,
        ceiling: u64,
        current_input: u64,
    ) -> Result<Self, ContextError> {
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

    fn first_user(&self) -> Option<u64> {
        self.users
            .iter()
            .find(|user| user.kind == PromotedInputKind::User)
            .map(|user| user.seq)
            .filter(|seq| *seq != self.current_input)
    }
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

/// Apply the request bounds and attach what the
/// retained compaction contributes.
fn finish<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    projected: Projected,
    (mut window, child_input): (UserWindow, Option<u64>),
    (retained, preserved): (
        Option<retained::RetainedContext>,
        Option<preserved::AssembledPreservedPrefix>,
    ),
) -> Result<RequestContext, ContextError> {
    let Projected {
        rows,
        bytes,
        response_order,
        messages: projected_messages,
        reasoning_omitted,
        mut mail,
        unknown_effects,
        ..
    } = projected;
    let (mut prefix_efforts, mut efforts) =
        preserved::compute_efforts(config, &window, &projected_messages, preserved.as_ref());
    let (preserved_ctx, parts, preserved_first_user, has_child_in_preserved) =
        preserved::finalize_preserved_and_retained(
            config,
            host,
            inbox,
            &mut window,
            &mut mail,
            preserved::TailProjection {
                projected_messages: &projected_messages,
                rows: &rows,
                response_order: &response_order,
                child_input,
                tail_bytes: bytes,
            },
            preserved::PreservedRetainedState {
                retained,
                preserved,
                prefix_efforts: &mut prefix_efforts,
                efforts: &mut efforts,
            },
        )?;
    let tail_first_user = window.first_user();
    // A prefix this request does not carry left nothing out of it.
    let reasoning_omitted = match preserved_ctx.reasoning_omitted {
        Some(prefix) => Some(prefix.beside(reasoning_omitted)),
        None => reasoning_omitted,
    };
    Ok(RequestContext {
        current_input: window.current_input,
        child_input: child_input.filter(|input| {
            has_child_in_preserved || window.users.iter().any(|user| user.seq == *input)
        }),
        ceiling: window.ceiling,
        preserved: preserved_ctx,
        rows,
        response_order,
        efforts,
        summary: parts.summary,
        original_users: parts.original_users,
        provider: parts.provider,
        identity: parts.identity,
        prefix: parts.prefix,
        retained_users: parts.users,
        trimmable_failed_users: window.trimmable_failed_users,
        omitted_failed_users: window.omitted_failed_users,
        shortened_retained_users: parts.shortened,
        reference: parts.reference,
        verified_evidence: parts.verified_evidence,
        mail,
        unknown_effects,
        first_user: preserved_first_user.or(tail_first_user),
        consolidated_unknown_before: parts.consolidated_unknown_before,
        reasoning_omitted,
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

#[cfg(feature = "testkit")]
pub use lineage::RequestContext;
#[cfg(not(feature = "testkit"))]
pub(crate) use lineage::RequestContext;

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
        until,
        (continuation_required, provider_summaries, true),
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
        until,
        (continuation_required, provider_summaries, true),
    )
}
