//! Assemble the verbatim preserved leading prefix `[0..preserved_prefix_until)`
//! of a `scc-warm-prefix-v5` compaction from durable history.

use std::collections::BTreeSet;

use grapt_provider::CodexInputItem;
use grapt_session::inbox::{ExposedStore, Inbox, PromotedInputKind, PromotedMessage};
use grapt_types::EventSeq;

use crate::response_order::ResponseOrder;

use super::assistant::{self, AssistantScope};
use super::exchanges;
use super::lineage::{self, ForkLineage};
use super::{
    push_delivered_rows, refuse_declared_overflow, Conversation, RequestContextConfig, UserWindow,
};
use crate::continuation::context_error::ContextError;
use crate::continuation::retained::RetainedContext;
use crate::continuation::rows::{context_item_sizes, ContextBytes, MAX_CONTINUATION_ROWS};
use crate::continuation::tool_outputs::ToolOutputFormatHost;
use crate::continuation::user_input::{self, FailedInputDisposition};

/// Durable items reconstructed verbatim for `[0..until)` ahead of a compaction
/// boundary delta and summary.
pub(super) struct AssembledPreservedPrefix {
    pub(super) until: u64,
    pub(super) users: Vec<PromotedMessage>,
    pub(super) messages: Vec<grapt_session::AssistantMessage>,
    pub(super) rows: Vec<(u64, CodexInputItem)>,
    pub(super) bytes: ContextBytes,
    pub(super) response_order: ResponseOrder,
    pub(super) mail: BTreeSet<u64>,
    pub(super) unknown_notices: BTreeSet<u64>,
    pub(super) unknown_effects: BTreeSet<u64>,
    pub(super) trimmable_failed_users: BTreeSet<u64>,
    pub(super) omitted_failed_users: BTreeSet<u64>,
    pub(super) first_user: Option<u64>,
}

/// Reconstruct `[0..prefix_until)` when `retained` carries a warm prefix and
/// `config.summary_floor` is absent, removing covered users from `window`.
pub(super) fn assemble_if_present<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    retained: Option<&RetainedContext>,
    lineage: &ForkLineage,
    window: &mut UserWindow,
    reasoning_bytes: &mut usize,
) -> Result<Option<AssembledPreservedPrefix>, ContextError> {
    let Some((context, prefix_until)) = retained.and_then(|context| {
        context
            .preserved_prefix_until
            .filter(|until| config.summary_floor.is_none() && until.value() <= window.current_input)
            .map(|prefix_until| (context, prefix_until))
    }) else {
        return Ok(None);
    };
    if has_promoted_instruction_updates(inbox.store(), config.session, context.rewritten_at)? {
        return Ok(None);
    }
    let assembled = assemble_preserved_prefix(
        config,
        host,
        inbox,
        (context, prefix_until),
        lineage,
        (window.ceiling, window.current_input),
        reasoning_bytes,
    )?;
    window.users.retain(|user| user.seq >= prefix_until.value());
    Ok(Some(assembled))
}

/// Whether a visible `session.instructions.updated.*` event after the latest
/// baseline reset (`session.revert.committed.*` / `session.moved.*`) occurred
/// before `rewritten_at`, OR a visible reset occurred at/after `rewritten_at`,
/// meaning the leading `system` prompt changed across this compaction.
pub(crate) fn has_promoted_instruction_updates(
    store: &grapt_store::write::EventStore,
    session: &grapt_types::SessionId,
    rewritten_at: EventSeq,
) -> Result<bool, ContextError> {
    let conn = store.connection();
    let visible = grapt_store::history_visibility::HistoryVisibility::read(conn, session)
        .map_err(|error| ContextError::from(error.to_string()))?
        .sql("seq");
    let before = i64::try_from(rewritten_at.value()).unwrap_or(i64::MAX);
    let reset_after: bool = conn
        .query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 AND {visible}
                 AND (type LIKE 'session.revert.committed.%' OR type LIKE 'session.moved.%')
                 AND seq >= ?2)"
            ),
            (session.as_str(), before),
            |row| row.get(0),
        )
        .map_err(|error| ContextError::from(error.to_string()))?;
    if reset_after {
        return Ok(true);
    }
    let latest_reset: Option<i64> = conn
        .query_row(
            &format!(
                "SELECT MAX(seq) FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 AND {visible}
                 AND (type LIKE 'session.revert.committed.%' OR type LIKE 'session.moved.%')
                 AND seq < ?2"
            ),
            (session.as_str(), before),
            |row| row.get(0),
        )
        .map_err(|error| ContextError::from(error.to_string()))?;
    let count: i64 = conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 AND {visible}
                 AND type LIKE 'session.instructions.updated.%'
                 AND (?2 IS NULL OR seq > ?2) AND seq < ?3
                 AND (NOT json_valid(data)
                      OR json_type(data, '$.delta') != 'object'
                      OR json_extract(data, '$.delta') != '{{}}')"
            ),
            (session.as_str(), latest_reset, before),
            |row| row.get(0),
        )
        .map_err(|error| ContextError::from(error.to_string()))?;
    Ok(count > 1)
}

fn load_prefix_users<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    inbox: &Inbox<S>,
    prefix_until: EventSeq,
    ceiling: u64,
    current_input_seq: u64,
) -> Result<(UserWindow, Option<u64>), ContextError> {
    let mut users = inbox
        .promoted_messages_window(config.session, prefix_until, MAX_CONTINUATION_ROWS)
        .map_err(ContextError::UserHistoryUnreadable)?;
    users.retain(|user| user.seq < ceiling);
    users.sort_by_key(|user| user.seq);
    let mut trimmable_failed_users = BTreeSet::new();
    let mut omitted_failed_users = BTreeSet::new();
    for user in &mut users {
        match user_input::omit_failed_input(
            inbox,
            config.artifacts,
            config.session,
            config.input,
            user,
        )? {
            FailedInputDisposition::TrimmableOnOverflow => {
                trimmable_failed_users.insert(user.seq);
            }
            FailedInputDisposition::Omitted => {
                omitted_failed_users.insert(user.seq);
            }
            FailedInputDisposition::Keep => {}
        }
    }
    let first_user = users
        .iter()
        .find(|user| user.kind == PromotedInputKind::User)
        .map(|user| user.seq)
        .filter(|seq| *seq != current_input_seq);
    Ok((
        UserWindow {
            users,
            ceiling,
            current_input: current_input_seq,
            trimmable_failed_users,
            omitted_failed_users,
        },
        first_user,
    ))
}

/// Reconstruct `[0..prefix_until)` using the exact durable projection rules so
/// post-compaction and post-restart wire bytes match the pre-compaction prefix.
fn assemble_preserved_prefix<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    (retained, prefix_until): (&RetainedContext, EventSeq),
    lineage: &ForkLineage,
    (window_ceiling, current_input_seq): (u64, u64),
    reasoning_bytes: &mut usize,
) -> Result<AssembledPreservedPrefix, ContextError> {
    let ceiling = prefix_until.value().min(window_ceiling);
    let (prefix_window, first_user) =
        load_prefix_users(config, inbox, prefix_until, ceiling, current_input_seq)?;
    refuse_declared_overflow(config, host, inbox, None, Some(prefix_until))?;
    let history = exchanges::durable_history(config, host, inbox, None, Some(prefix_until))?;
    let mut conversation = Conversation::default();
    for user in &prefix_window.users {
        conversation.push(user.seq, user_input::input(config.artifacts, user, host)?)?;
    }
    lineage::push_subagent_boundary(
        config,
        &mut conversation,
        lineage,
        ceiling,
        None,
        Some(prefix_until),
    )?;
    let scope = AssistantScope {
        ceiling,
        inherited_before: lineage.inherited_before,
        summarized: Some(retained.source_head.value()),
        rewritten_at: Some(retained.rewritten_at),
        preserved_prefix_until: Some(prefix_until),
    };
    let projection = assistant::push_assistant_content(
        config,
        &mut conversation,
        &history,
        host.builtin_tools(),
        &scope,
        reasoning_bytes,
    )?;
    let _ = exchanges::push_tool_exchanges(
        config,
        host,
        inbox,
        &mut conversation,
        &history,
        &prefix_window,
        &projection.native_search_calls,
    )?;
    push_delivered_rows(
        config,
        inbox,
        &mut conversation,
        &history.messages,
        (None, Some(prefix_until)),
        ceiling,
    )?;
    // Merge preserved unknown-effect notices BEFORE ResponseOrder::prepare and
    // target/join validation so nested unknown effects never split tool groups
    // and `is_valid_for_target` checks the exact emitted sequence.
    let shown: BTreeSet<u64> = conversation.rows.iter().map(|(seq, _)| *seq).collect();
    let mut unknown_notices = BTreeSet::new();
    for (seq, notice) in crate::continuation::unknown_effects::notices_in_prefix(
        inbox.store(),
        config.session,
        ceiling,
        &shown,
    )? {
        conversation.push(seq, notice)?;
        unknown_notices.insert(seq);
    }
    finalize_preserved_prefix(
        prefix_until.value(),
        conversation,
        history,
        prefix_window,
        first_user,
        unknown_notices,
    )
}

fn finalize_preserved_prefix(
    until: u64,
    conversation: Conversation,
    history: exchanges::DurableHistory,
    prefix_window: UserWindow,
    first_user: Option<u64>,
    unknown_notices: BTreeSet<u64>,
) -> Result<AssembledPreservedPrefix, ContextError> {
    let Conversation {
        mut rows,
        mut bytes,
        mail,
        recorded,
        unknown_effects,
    } = conversation;
    rows.sort_by_key(|(seq, _)| *seq);
    if rows.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err("two preserved prefix items claim the same durable sequence".into());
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
            bytes = bytes.saturating_sub(context_item_sizes(item));
        }
        kept
    });
    let messages = history
        .messages
        .into_iter()
        .filter(|message| response_order.contains_message(message))
        .collect();
    Ok(AssembledPreservedPrefix {
        until,
        users: prefix_window.users,
        messages,
        rows,
        bytes,
        response_order,
        mail,
        unknown_notices,
        unknown_effects,
        trimmable_failed_users: prefix_window.trimmable_failed_users,
        omitted_failed_users: prefix_window.omitted_failed_users,
        first_user,
    })
}

/// Reconstruct effort updates independently for the preserved prefix and tail
/// so a broken effort regime in the tail never retroactively mutates or drops
/// `EffortUpdate`s inside `[0..preserved.until)`.
pub(super) fn compute_efforts(
    config: &RequestContextConfig<'_>,
    window: &UserWindow,
    projected_messages: &[grapt_session::AssistantMessage],
    preserved: Option<&AssembledPreservedPrefix>,
) -> (
    std::collections::BTreeMap<u64, grapt_provider::ReasoningEffort>,
    std::collections::BTreeMap<u64, grapt_provider::ReasoningEffort>,
) {
    let Some(assembled) = preserved else {
        return (
            std::collections::BTreeMap::new(),
            crate::continuation::effort::updates(
                &window.users,
                projected_messages,
                window.ceiling,
                config.redeemer,
            ),
        );
    };
    let (prefix_efforts, established) = crate::continuation::effort::updates_prefix(
        &assembled.users,
        &assembled.messages,
        assembled.until,
        config.redeemer,
    );
    let tail_efforts = crate::continuation::effort::updates_from(
        established,
        &window.users,
        projected_messages,
        window.ceiling,
        config.redeemer,
    );
    (prefix_efforts, tail_efforts)
}

/// Re-validate an assembled preserved prefix and its boundary join against
/// `target` (e.g. after a cross-provider route or model switch).
pub(super) fn is_valid_for_target(
    assembled: &AssembledPreservedPrefix,
    prefix_efforts: &std::collections::BTreeMap<u64, grapt_provider::ReasoningEffort>,
    delta_prefix: &[CodexInputItem],
    summary: Option<&str>,
    original_users: bool,
    target: Option<&grapt_provider::CompactionTarget>,
) -> bool {
    let items: Vec<CodexInputItem> = assembled
        .response_order
        .emit_positioned(assembled.rows.clone(), prefix_efforts)
        .into_iter()
        .map(|(_, item)| item)
        .collect();
    let Ok(validated) = grapt_provider::validate_preserved_prefix(&items, target) else {
        return false;
    };
    let leading = crate::continuation::prefix_preservation::delta_leading_role(delta_prefix);
    let join_ok = match target {
        Some(target) => {
            grapt_provider::validate_preserved_prefix_join(target.family(), &validated, leading)
        }
        None => {
            !(validated.tail_role == grapt_provider::PrefixTailRole::Assistant
                && leading == grapt_provider::MessageRole::Assistant
                && validated.tail_has_reasoning)
        }
    };
    if !join_ok {
        return false;
    }
    let summary_item = summary.map(|text| {
        CodexInputItem::Message(grapt_provider::InputMessage {
            role: grapt_provider::MessageRole::Assistant,
            content: crate::continuation::retained_users::labelled_summary(text, original_users),
        })
    });
    crate::continuation::prefix_preservation::validate_joined_response_groups(
        &items,
        delta_prefix,
        summary_item.as_ref(),
    )
}

/// Commit a validated `AssembledPreservedPrefix` into `PreservedPrefixContext`
/// and merge its auxiliary metadata into `window` and `mail`.
pub(super) fn commit_preserved(
    assembled: AssembledPreservedPrefix,
    efforts: std::collections::BTreeMap<u64, grapt_provider::ReasoningEffort>,
    child_input: Option<u64>,
    window: &mut UserWindow,
    mail: &mut BTreeSet<u64>,
) -> (super::PreservedPrefixContext, Option<u64>, bool) {
    let has_child =
        child_input.is_some_and(|input| assembled.users.iter().any(|user| user.seq == input));
    mail.extend(assembled.mail);
    window
        .trimmable_failed_users
        .extend(assembled.trimmable_failed_users);
    window
        .omitted_failed_users
        .extend(assembled.omitted_failed_users);
    (
        super::PreservedPrefixContext {
            until: Some(assembled.until),
            rows: assembled.rows,
            response_order: assembled.response_order,
            efforts,
            unknown_notices: assembled.unknown_notices,
            unknown_effects: assembled.unknown_effects,
        },
        assembled.first_user,
        has_child,
    )
}

type EffortMap = std::collections::BTreeMap<u64, grapt_provider::ReasoningEffort>;

/// Post-compaction tail projection metadata checked alongside any preserved
/// prefix.
pub(super) struct TailProjection<'a> {
    pub(super) projected_messages: &'a [grapt_session::AssistantMessage],
    pub(super) rows: &'a [(u64, CodexInputItem)],
    pub(super) response_order: &'a ResponseOrder,
    pub(super) child_input: Option<u64>,
    pub(super) tail_bytes: ContextBytes,
}

/// Mutable preserved-prefix and effort state finalized alongside `retained`.
pub(super) struct PreservedRetainedState<'a> {
    pub(super) retained: Option<RetainedContext>,
    pub(super) preserved: Option<AssembledPreservedPrefix>,
    pub(super) prefix_efforts: &'a mut EffortMap,
    pub(super) efforts: &'a mut EffortMap,
}

pub(super) type FinalizedPreserved = (
    super::PreservedPrefixContext,
    super::RetainedParts,
    Option<u64>,
    bool,
);

/// Validate bounds and cross-provider compatibility for `preserved` beside
/// `retained`, degrading cleanly to `preserved_prefix_until = None` if the
/// target family or response groups cannot replay the stored prefix.
pub(super) fn finalize_preserved_and_retained<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    window: &mut UserWindow,
    mail: &mut BTreeSet<u64>,
    tail: TailProjection<'_>,
    mut state: PreservedRetainedState<'_>,
) -> Result<FinalizedPreserved, ContextError> {
    use crate::continuation::context_error::Bound;
    use crate::continuation::rows::{
        MAX_CONTEXT_BYTES, MAX_CONTEXT_IMAGE_BYTES, MAX_CONTEXT_ITEMS, MAX_REQUEST_IMAGES,
    };
    let check_and_parts = |preserved: Option<&AssembledPreservedPrefix>,
                           prefix_efforts: &EffortMap,
                           efforts: &EffortMap|
     -> Result<super::RetainedParts, ContextError> {
        let mut bytes = tail
            .tail_bytes
            .saturating_add(preserved.map_or(ContextBytes::default(), |p| p.bytes));
        bytes.text = bytes.text.saturating_add(
            prefix_efforts
                .values()
                .chain(efforts.values())
                .map(|value| value.as_str().len())
                .sum::<usize>(),
        );
        if bytes.text > MAX_CONTEXT_BYTES {
            return Err(ContextError::over_bytes(Bound::Conversation, bytes.text));
        }
        if bytes.images > MAX_CONTEXT_IMAGE_BYTES {
            return Err(ContextError::over_image_bytes(
                Bound::Conversation,
                bytes.images,
            ));
        }
        if bytes.image_count > MAX_REQUEST_IMAGES {
            return Err(ContextError::over_images(
                Bound::Conversation,
                bytes.image_count,
            ));
        }
        let grouped = preserved.map_or(0, |p| p.rows.len() + p.response_order.boundaries())
            + tail.rows.len()
            + tail.response_order.boundaries()
            + usize::from(tail.child_input.is_some());
        if grouped > MAX_CONTEXT_ITEMS {
            return Err(ContextError::over_items(Bound::ResponseGroups, grouped));
        }
        let total_items = grouped + prefix_efforts.len() + efforts.len();
        if total_items > MAX_CONTEXT_ITEMS {
            return Err(ContextError::over_items(Bound::Conversation, total_items));
        }
        super::retained_parts(
            config,
            host,
            inbox,
            state.retained.as_ref(),
            preserved.map(|p| EventSeq::new(p.until)),
            bytes,
            total_items,
        )
    };
    let mut parts = check_and_parts(
        state.preserved.as_ref(),
        state.prefix_efforts,
        state.efforts,
    )?;
    if let Some(assembled) = state.preserved.as_ref() {
        if !is_valid_for_target(
            assembled,
            state.prefix_efforts,
            &parts.prefix,
            parts.summary.as_deref(),
            parts.original_users,
            config.redeemer,
        ) {
            state.preserved = None;
            state.prefix_efforts.clear();
            *state.efforts = crate::continuation::effort::updates(
                &window.users,
                tail.projected_messages,
                window.ceiling,
                config.redeemer,
            );
            parts = check_and_parts(None, state.prefix_efforts, state.efforts)?;
        }
    }
    let (preserved_ctx, first_user, has_child) = match state.preserved {
        Some(assembled) => commit_preserved(
            assembled,
            std::mem::take(state.prefix_efforts),
            tail.child_input,
            window,
            mail,
        ),
        None => (super::PreservedPrefixContext::default(), None, false),
    };
    Ok((preserved_ctx, parts, first_user, has_child))
}

/// Non-durable overlay items and tracked unknown-effect notices merged into a
/// request context.
pub(super) struct MergedOverlays {
    pub(super) overlay: Vec<CodexInputItem>,
    pub(super) unknown_notices: Vec<(u64, CodexInputItem)>,
}

/// Route epoch instruction updates and unknown-effect notices into either
/// `context.preserved.rows` (for `seq < preserved.until`) or `context.rows`.
pub(super) fn merge_overlays<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    inbox: &Inbox<S>,
    context: &mut super::RequestContext,
    bytes: &mut ContextBytes,
    updates: &[(EventSeq, CodexInputItem)],
) -> Result<MergedOverlays, ContextError> {
    let mut overlay = Vec::new();
    for (seq, item) in updates
        .iter()
        .filter(|(seq, _)| seq.value() < context.ceiling)
    {
        if context
            .preserved
            .until
            .is_some_and(|until| seq.value() < until)
        {
            crate::continuation::context_error::push_context(
                &mut context.preserved.rows,
                bytes,
                seq.value(),
                item.clone(),
            )?;
        } else {
            crate::continuation::context_error::push_context(
                &mut context.rows,
                bytes,
                seq.value(),
                item.clone(),
            )?;
        }
        overlay.push(item.clone());
    }
    let shown = context
        .preserved
        .rows
        .iter()
        .chain(context.rows.iter())
        .map(|(seq, _)| *seq)
        .collect();
    let notices = match context.preserved.until {
        Some(until) => crate::continuation::unknown_effects::notices_preserving(
            inbox.store(),
            config.session,
            context.ceiling,
            Some(until),
            &shown,
        )?,
        None => crate::continuation::unknown_effects::notices(
            inbox.store(),
            config.session,
            context.ceiling,
            &shown,
        )?,
    };
    let mut unknown_notices = Vec::new();
    for (seq, notice) in notices {
        if context.preserved.until.is_some_and(|until| seq < until) {
            // Already merged before ResponseOrder::prepare and target validation.
            continue;
        }
        if context
            .consolidated_unknown_before
            .is_some_and(|cut| seq < cut)
        {
            continue;
        }
        unknown_notices.push((seq, notice.clone()));
        crate::continuation::context_error::push_context(&mut context.rows, bytes, seq, notice)?;
    }
    context.preserved.rows.sort_by_key(|(seq, _)| *seq);
    if context
        .preserved
        .rows
        .windows(2)
        .any(|rows| rows[0].0 == rows[1].0)
    {
        return Err("instruction update repeats a conversation position".into());
    }
    Ok(MergedOverlays {
        overlay,
        unknown_notices,
    })
}

/// Total projected content bytes (split text vs image) across preserved prefix,
/// tail, efforts, boundary delta, summary, and provider compaction items.
pub(super) fn context_bytes(context: &super::RequestContext) -> ContextBytes {
    let mut totals = context
        .preserved
        .rows
        .iter()
        .chain(context.rows.iter())
        .map(|(_, item)| context_item_sizes(item))
        .fold(ContextBytes::default(), ContextBytes::saturating_add);
    totals.text = totals.text.saturating_add(
        context
            .preserved
            .efforts
            .values()
            .chain(context.efforts.values())
            .map(|value| value.as_str().len())
            .sum::<usize>(),
    );
    totals = context
        .prefix
        .iter()
        .chain(context.provider.iter())
        .map(context_item_sizes)
        .fold(totals, ContextBytes::saturating_add);
    totals.text = totals
        .text
        .saturating_add(context.summary.as_deref().map_or(0, |summary| {
            crate::continuation::retained_users::labelled_summary(summary, context.original_users)
                .len()
        }));
    totals
}
