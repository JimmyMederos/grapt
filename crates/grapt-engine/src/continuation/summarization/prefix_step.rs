//! Warm preserved-prefix selection and pre-commit step-down helpers for
//! [`super::prepare_at`].

use grapt_provider::CodexInputItem;
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_types::{CompactionId, EventSeq};

use super::{summary_messages, summary_prefix, Coverage, SummaryPreparation, SummaryReadError};
use crate::continuation::prefix_preservation::{
    self, PrefixBudget, PrefixPlanInput, PreservedPrefixPlan,
};
use crate::continuation::request_context::{RequestContext, RequestContextConfig};
use crate::continuation::retained::RetainedContext;
use crate::continuation::rows::context_item_bytes;
use crate::continuation::tool_outputs::ToolOutputFormatHost;

/// Selected warm prefix plus the deduplicated boundary delta covering
/// `[preserved_prefix_until..from)`.
pub(super) struct SelectedPrefix {
    pub(super) plan: PreservedPrefixPlan,
    pub(super) until: Option<u64>,
    pub(super) items: Vec<CodexInputItem>,
    pub(super) bytes: usize,
    pub(super) kept_removable_bytes: usize,
    pub(super) delta: Vec<CodexInputItem>,
    pub(super) retained_users: usize,
    pub(super) tool_ledger_index: Option<usize>,
}

/// Coordinates and budgets for selecting the initial warm prefix and building
/// the final [`SummaryPreparation`].
pub(super) struct BuildPreparationArgs<'a> {
    pub(super) context: &'a RequestContext,
    pub(super) loaded: Option<&'a RetainedContext>,
    pub(super) messages: &'a [grapt_session::AssistantMessage],
    pub(super) compaction: &'a CompactionId,
    pub(super) from: u64,
    pub(super) head: u64,
    pub(super) current_seq: u64,
    pub(super) base_removed_bytes: usize,
    pub(super) history_bytes: u64,
    pub(super) coverage: Coverage,
    pub(super) text: String,
    pub(super) recent: Vec<u16>,
    pub(super) quote: Option<super::Quote>,
    pub(super) previous_generation: Option<grapt_types::EventId>,
    pub(super) source_epoch: grapt_types::ContextEpoch,
}

/// Select the warm preserved prefix, compute deduplicated boundary facts, and
/// build the [`SummaryPreparation`].
pub(super) fn build_preparation<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    args: BuildPreparationArgs<'_>,
) -> Result<SummaryPreparation, SummaryReadError> {
    let selected = select(
        config,
        host,
        inbox,
        SelectPrefixArgs {
            context: args.context,
            loaded: args.loaded,
            messages: args.messages,
            compaction: args.compaction,
            from: args.from,
            head: args.head,
            current_seq: args.current_seq,
            base_removed_bytes: args.base_removed_bytes,
            history_bytes: args.history_bytes,
            coverage: args.coverage,
        },
    )?;
    let (retained, tail_retained_bytes) =
        super::quote::retained_rows(args.context, args.from, args.current_seq, selected.until)?;
    let retained_bytes = selected
        .bytes
        .checked_add(tail_retained_bytes)
        .ok_or(SummaryReadError::RetainedByteOverflow)?;
    let removed_bytes = args
        .base_removed_bytes
        .saturating_sub(selected.kept_removable_bytes);
    let current_before_cut = (args.current_seq < args.from)
        .then(|| {
            args.context
                .preserved
                .rows
                .iter()
                .chain(args.context.rows.iter())
                .find(|(seq, _)| *seq == args.current_seq)
                .map(|(seq, item)| (*seq, item.clone()))
        })
        .flatten();
    let protected_minimum = super::protected_minimum_items(
        args.context,
        &selected.delta,
        selected.retained_users,
        args.from,
        args.current_seq,
    );
    let replaced = super::replaced(args.context);
    Ok(SummaryPreparation {
        text: args.text,
        selection: crate::continuation::retained::Selection {
            session: config.session.clone(),
            input: config.input.clone(),
            compaction: args.compaction.clone(),
            from: args.from,
            source_head: args.head,
            preserved_prefix_until: selected.until,
            admission: None,
            server: None,
            summary_plan: None,
        },
        preserved_prefix: selected.items,
        preserved_plan: selected.plan,
        prefix: selected.delta,
        tool_ledger_index: selected.tool_ledger_index,
        retained,
        protected_minimum,
        recent: args.recent,
        previous_generation: args.previous_generation,
        source_epoch: args.source_epoch,
        removed_bytes,
        base_removed_bytes: args.base_removed_bytes,
        retained_bytes,
        current_before_cut,
        quote: args.quote,
        replaced,
    })
}

/// Coordinates and budgets for selecting the initial warm prefix.
struct SelectPrefixArgs<'a> {
    pub(super) context: &'a RequestContext,
    pub(super) loaded: Option<&'a RetainedContext>,
    pub(super) messages: &'a [grapt_session::AssistantMessage],
    pub(super) compaction: &'a CompactionId,
    pub(super) from: u64,
    pub(super) head: u64,
    pub(super) current_seq: u64,
    pub(super) base_removed_bytes: usize,
    pub(super) history_bytes: u64,
    pub(super) coverage: Coverage,
}

/// Choose the longest join-safe warm preserved prefix `[0..until)` strictly
/// below `args.from`, returning the ordered candidate plan for pre-commit
/// step-down and the matching deduplicated boundary delta.
fn select<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    args: SelectPrefixArgs<'_>,
) -> Result<SelectedPrefix, SummaryReadError> {
    let plan = if args.coverage == Coverage::Text && config.summary_floor.is_none() {
        let prior_prefix_cap = args
            .loaded
            .map(|prior| prior.preserved_prefix_until.map_or(0, EventSeq::value));
        let chained_messages = match args.loaded.and_then(|prior| prior.preserved_prefix_until) {
            Some(until) => Some(summary_messages(inbox, config.session, None, Some(until))?),
            None => None,
        };
        let prefix_messages = chained_messages.as_deref().unwrap_or(args.messages);
        let positioned = args.context.emit_leading_positioned();
        prefix_preservation::plan_preserved_prefix(&PrefixPlanInput {
            positioned: &positioned,
            messages: prefix_messages,
            compaction_cut: args.from,
            total_removable_bytes: args.base_removed_bytes,
            governing_objective_seq: args.context.first_user.unwrap_or(args.current_seq),
            current_seq: args.current_seq,
            prior_prefix_cap,
            target: config.redeemer,
            budget: PrefixBudget::for_window(args.history_bytes, config.retained_users.unit_cap()),
        })?
    } else {
        PreservedPrefixPlan::default()
    };

    for (index, candidate) in plan.candidates.iter().enumerate().rev() {
        let (delta, retained_users, tool_ledger_index) = summary_prefix(
            config,
            host,
            inbox,
            args.compaction,
            Some(EventSeq::new(candidate.until)),
            args.from,
            args.head,
        )?;
        let leading = prefix_preservation::delta_leading_role(&delta);
        if prefix_preservation::join_compatible(config.redeemer, candidate, leading) {
            let candidate = *candidate;
            let items = plan.items_for(&candidate).to_vec();
            let mut trimmed = plan;
            trimmed.candidates.truncate(index + 1);
            trimmed.items.truncate(candidate.item_count);
            return Ok(SelectedPrefix {
                plan: trimmed,
                until: Some(candidate.until),
                items,
                bytes: candidate.bytes,
                kept_removable_bytes: candidate.kept_removable_bytes,
                delta,
                retained_users,
                tool_ledger_index,
            });
        }
    }

    let (delta, retained_users, tool_ledger_index) = summary_prefix(
        config,
        host,
        inbox,
        args.compaction,
        None,
        args.from,
        args.head,
    )?;
    Ok(SelectedPrefix {
        plan: PreservedPrefixPlan::default(),
        until: None,
        items: Vec::new(),
        bytes: 0,
        kept_removable_bytes: 0,
        delta,
        retained_users,
        tool_ledger_index,
    })
}

/// Step `prepared` down to the next shorter join-safe preserved prefix
/// candidate, or drop `preserved_prefix_until` to `None` when no shorter
/// candidate fits. Used by pre-commit fit validation before refusing.
pub fn step_down<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    prepared: &mut SummaryPreparation,
) -> Result<bool, SummaryReadError> {
    let Some(current_until) = prepared.selection.preserved_prefix_until else {
        return Ok(false);
    };
    prepared
        .preserved_plan
        .candidates
        .retain(|candidate| candidate.until < current_until);
    let from = prepared.selection.from;
    let head = prepared.selection.source_head;
    let compaction = prepared.selection.compaction.clone();
    for (index, candidate) in prepared.preserved_plan.candidates.iter().enumerate().rev() {
        let (delta, _, tool_ledger_index) = summary_prefix(
            config,
            host,
            inbox,
            &compaction,
            Some(EventSeq::new(candidate.until)),
            from,
            head,
        )?;
        let leading = prefix_preservation::delta_leading_role(&delta);
        if prefix_preservation::join_compatible(config.redeemer, candidate, leading) {
            let until = candidate.until;
            let bytes = candidate.bytes;
            let kept_removable = candidate.kept_removable_bytes;
            let items = prepared.preserved_plan.items_for(candidate).to_vec();
            prepared.preserved_plan.candidates.truncate(index + 1);
            prepared.preserved_plan.items.truncate(items.len());
            restore_current_if_uncovered(prepared, Some(until));
            let tail_bytes = tail_bytes(prepared)?;
            prepared.selection.preserved_prefix_until = Some(until);
            prepared.preserved_prefix = items;
            prepared.prefix = delta;
            prepared.tool_ledger_index = tool_ledger_index;
            prepared.removed_bytes = prepared.base_removed_bytes.saturating_sub(kept_removable);
            prepared.retained_bytes = bytes
                .checked_add(tail_bytes)
                .ok_or(SummaryReadError::RetainedByteOverflow)?;
            return Ok(true);
        }
    }
    let (delta, _, tool_ledger_index) =
        summary_prefix(config, host, inbox, &compaction, None, from, head)?;
    prepared.preserved_plan.candidates.clear();
    prepared.preserved_plan.items.clear();
    restore_current_if_uncovered(prepared, None);
    let tail_bytes = tail_bytes(prepared)?;
    prepared.selection.preserved_prefix_until = None;
    prepared.preserved_prefix.clear();
    prepared.prefix = delta;
    prepared.tool_ledger_index = tool_ledger_index;
    prepared.removed_bytes = prepared.base_removed_bytes;
    prepared.retained_bytes = tail_bytes;
    Ok(true)
}

fn tail_bytes(prepared: &SummaryPreparation) -> Result<usize, SummaryReadError> {
    prepared
        .retained
        .iter()
        .try_fold(0usize, |acc, item| {
            acc.checked_add(context_item_bytes(item))
        })
        .ok_or(SummaryReadError::RetainedByteOverflow)
}

fn restore_current_if_uncovered(prepared: &mut SummaryPreparation, next_until: Option<u64>) {
    let was_covered = prepared
        .selection
        .preserved_prefix_until
        .zip(prepared.current_before_cut.as_ref())
        .is_some_and(|(until, (seq, _))| *seq < until);
    let now_covered = next_until
        .zip(prepared.current_before_cut.as_ref())
        .is_some_and(|(until, (seq, _))| *seq < until);
    if was_covered && !now_covered {
        if let Some((_, item)) = &prepared.current_before_cut {
            prepared.retained.insert(0, item.clone());
        }
    }
}
