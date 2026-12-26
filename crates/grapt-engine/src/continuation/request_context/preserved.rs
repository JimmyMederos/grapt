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
use crate::continuation::rows::{context_item_bytes, MAX_CONTINUATION_ROWS};
use crate::continuation::tool_outputs::ToolOutputFormatHost;
use crate::continuation::user_input::{self, FailedInputDisposition};

/// Durable items reconstructed verbatim for `[0..until)` ahead of a compaction
/// boundary delta and summary.
pub(super) struct AssembledPreservedPrefix {
    pub(super) until: u64,
    pub(super) users: Vec<PromotedMessage>,
    pub(super) messages: Vec<grapt_session::AssistantMessage>,
    pub(super) rows: Vec<(u64, CodexInputItem)>,
    pub(super) bytes: usize,
    pub(super) response_order: ResponseOrder,
    pub(super) mail: BTreeSet<u64>,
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
) -> Result<Option<AssembledPreservedPrefix>, ContextError> {
    let Some((context, prefix_until)) = retained.and_then(|context| {
        context
            .preserved_prefix_until
            .filter(|_| config.summary_floor.is_none())
            .map(|prefix_until| (context, prefix_until))
    }) else {
        return Ok(None);
    };
    let assembled = assemble_preserved_prefix(
        config,
        host,
        inbox,
        context,
        prefix_until,
        lineage,
        (window.ceiling, window.current_input),
    )?;
    window.users.retain(|user| user.seq >= prefix_until.value());
    Ok(Some(assembled))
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
    retained: &RetainedContext,
    prefix_until: EventSeq,
    lineage: &ForkLineage,
    (window_ceiling, current_input_seq): (u64, u64),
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
    let native_search_calls = assistant::push_assistant_content(
        config,
        &mut conversation,
        &history.messages,
        &history.calls,
        &history.projections,
        host.builtin_tools(),
        &scope,
    )?;
    let _ = exchanges::push_tool_exchanges(
        config,
        host,
        inbox,
        &mut conversation,
        &history,
        &prefix_window,
        &native_search_calls,
    )?;
    push_delivered_rows(
        config,
        inbox,
        &mut conversation,
        &history.messages,
        (None, Some(prefix_until)),
        ceiling,
    )?;
    finalize_preserved_prefix(
        prefix_until.value(),
        conversation,
        history,
        prefix_window,
        first_user,
    )
}

fn finalize_preserved_prefix(
    until: u64,
    conversation: Conversation,
    history: exchanges::DurableHistory,
    prefix_window: UserWindow,
    first_user: Option<u64>,
) -> Result<AssembledPreservedPrefix, ContextError> {
    let Conversation {
        mut rows,
        mut bytes,
        mail,
        recorded,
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
            bytes = bytes.saturating_sub(context_item_bytes(item));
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
        trimmable_failed_users: prefix_window.trimmable_failed_users,
        omitted_failed_users: prefix_window.omitted_failed_users,
        first_user,
    })
}

/// Merge preserved-prefix and tail users/messages for chronological effort
/// reconstruction, splitting the resulting effort updates at `preserved.until`.
pub(super) fn merge_efforts(
    config: &RequestContextConfig<'_>,
    window: &mut UserWindow,
    projected_messages: Vec<grapt_session::AssistantMessage>,
    child_input: Option<u64>,
    mail: &mut BTreeSet<u64>,
    bytes: &mut usize,
    preserved: Option<AssembledPreservedPrefix>,
) -> (
    super::PreservedPrefixContext,
    std::collections::BTreeMap<u64, grapt_provider::ReasoningEffort>,
    Option<u64>,
    bool,
) {
    let Some(assembled) = preserved else {
        let efforts = crate::continuation::effort::updates(
            &window.users,
            &projected_messages,
            window.ceiling,
            config.redeemer,
        );
        return (
            super::PreservedPrefixContext::default(),
            efforts,
            None,
            false,
        );
    };
    let mut combined_users = assembled.users;
    combined_users.extend(window.users.iter().cloned());
    let mut combined_messages = assembled.messages;
    combined_messages.extend(projected_messages);
    let mut all_efforts = crate::continuation::effort::updates(
        &combined_users,
        &combined_messages,
        window.ceiling,
        config.redeemer,
    );
    let tail_efforts = all_efforts.split_off(&assembled.until);
    let has_child =
        child_input.is_some_and(|input| combined_users.iter().any(|user| user.seq == input));
    *bytes = bytes.saturating_add(assembled.bytes);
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
            efforts: all_efforts,
        },
        tail_efforts,
        assembled.first_user,
        has_child,
    )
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
    bytes: &mut usize,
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
    let notices = crate::continuation::unknown_effects::notices(
        inbox.store(),
        config.session,
        context.ceiling,
        &shown,
    )?;
    let mut unknown_notices = Vec::new();
    for (seq, notice) in notices {
        if context.preserved.until.is_some_and(|until| seq < until) {
            crate::continuation::context_error::push_context(
                &mut context.preserved.rows,
                bytes,
                seq,
                notice,
            )?;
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

/// Total projected content bytes across preserved prefix, tail, efforts,
/// boundary delta, summary, and provider compaction items.
pub(super) fn context_bytes(context: &super::RequestContext) -> usize {
    context
        .preserved
        .rows
        .iter()
        .chain(context.rows.iter())
        .map(|(_, item)| context_item_bytes(item))
        .sum::<usize>()
        .saturating_add(
            context
                .preserved
                .efforts
                .values()
                .chain(context.efforts.values())
                .map(|value| value.as_str().len())
                .sum::<usize>(),
        )
        .saturating_add(context.prefix.iter().map(context_item_bytes).sum::<usize>())
        .saturating_add(context.summary.as_deref().map_or(0, |summary| {
            crate::continuation::retained_users::labelled_summary(summary, context.original_users)
                .len()
        }))
        .saturating_add(
            context
                .provider
                .iter()
                .map(context_item_bytes)
                .sum::<usize>(),
        )
}
