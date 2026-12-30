//! Warm preserved-prefix selection and pre-commit step-down helpers for
//! [`super::prepare_at`].

use std::collections::{BTreeMap, BTreeSet};

use grapt_provider::{CodexInputItem, InputMessage, MessageRole, ReasoningEffort};
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_session::instruction::{LAYERED_PREFIX, PREFIX_LAYOUT_KEY};
use grapt_types::{CompactionId, EventSeq};

use super::{summary_messages, summary_prefix, Coverage, SummaryPreparation, SummaryReadError};
use crate::continuation::prefix_preservation::{
    self, PrefixBudget, PrefixPlanInput, PreservedPrefixPlan,
};
use crate::continuation::request_context::{RequestContext, RequestContextConfig};
use crate::continuation::retained::RetainedContext;
use crate::continuation::rows::{context_item_bytes, MAX_CONTINUATION_ROWS};
use crate::continuation::tool_outputs::ToolOutputFormatHost;

/// Bound `summary_prefix` re-evaluations during initial candidate selection.
const MAX_SELECT_EVALS: usize = 8;

/// Bound `summary_prefix` re-evaluations during pre-commit step-down.
const MAX_STEP_DOWN_EVALS: usize = 4;

/// Maximum cumulative step-down iterations across `judged_summary` before
/// dropping `preserved_prefix_until` directly to `None`.
const MAX_TOTAL_STEP_DOWNS: usize = 4;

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
    let seed = super::protected_minimum_seed(args.context, args.from, args.current_seq);
    let protected_minimum = super::rebuild_protected_minimum(
        &seed,
        &selected.delta,
        selected.retained_users,
        selected.until,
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
        protected_minimum_seed: seed,
        recent: args.recent,
        previous_generation: args.previous_generation,
        source_epoch: args.source_epoch,
        removed_bytes,
        base_removed_bytes: args.base_removed_bytes,
        retained_bytes,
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

fn plan_candidates<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    inbox: &Inbox<S>,
    args: &SelectPrefixArgs<'_>,
) -> Result<PreservedPrefixPlan, SummaryReadError> {
    if args.coverage != Coverage::Text
        || config.summary_floor.is_some()
        || !instruction_baseline_stable(inbox, config.session)
    {
        return Ok(PreservedPrefixPlan::default());
    }
    let prior_prefix_cap = args
        .loaded
        .map(|prior| prior.preserved_prefix_until.map_or(0, EventSeq::value));
    // The next epoch re-establishes active context at the current prompt.
    // Do not promise a verbatim region spanning a retired annotation.
    let first = grapt_session::notice::turn_context::first_prompt(
        inbox.store().connection(),
        config.session,
    )
    .map_err(crate::continuation::context_error::ContextError::from)?;
    let prior_prefix_cap = prior_prefix_cap.into_iter().chain(first).min();
    let chained_messages = match args.loaded.and_then(|prior| prior.preserved_prefix_until) {
        Some(until) => Some(summary_messages(inbox, config.session, None, Some(until))?),
        None => None,
    };
    let prefix_messages = chained_messages.unwrap_or_else(|| args.messages.to_vec());
    let extra_notices = if args.context.preserved.until.is_none()
        && args.context.summary.is_none()
        && args.context.provider.is_empty()
    {
        let shown: BTreeSet<u64> = args.context.rows.iter().map(|(seq, _)| *seq).collect();
        crate::continuation::unknown_effects::notices_in_prefix(
            inbox.store(),
            config.session,
            args.from,
            &shown,
        )?
    } else {
        Vec::new()
    };
    let positioned = args
        .context
        .emit_leading_positioned_with_notices(extra_notices);
    let mut plan = prefix_preservation::plan_preserved_prefix(&PrefixPlanInput {
        positioned: &positioned,
        messages: &prefix_messages,
        compaction_cut: args.from,
        total_removable_bytes: args.base_removed_bytes,
        governing_objective_seq: args.context.first_user.unwrap_or(args.current_seq),
        current_seq: args.current_seq,
        prior_prefix_cap,
        target: config.redeemer,
        budget: PrefixBudget::for_window(args.history_bytes, config.retained_users.unit_cap()),
    })?;
    filter_effort_stable_candidates(inbox, config, args, &prefix_messages, &mut plan);
    Ok(plan)
}

/// Choose the longest join-safe, response-group-valid warm preserved prefix
/// `[0..until)` strictly below `args.from`, returning the ordered candidate
/// plan for pre-commit step-down and the matching deduplicated boundary delta.
fn select<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    host: &dyn ToolOutputFormatHost,
    inbox: &Inbox<S>,
    args: SelectPrefixArgs<'_>,
) -> Result<SelectedPrefix, SummaryReadError> {
    let plan = plan_candidates(config, inbox, &args)?;
    let summary_probe = summary_placeholder();
    let mut known_user_leading = false;
    let mut evals = 0usize;

    for (index, candidate) in plan.candidates.iter().enumerate().rev() {
        if known_user_leading
            && !prefix_preservation::join_compatible(config.redeemer, candidate, MessageRole::User)
        {
            continue;
        }
        if !prefix_preservation::join_compatible(config.redeemer, candidate, MessageRole::User)
            && !prefix_preservation::join_compatible(
                config.redeemer,
                candidate,
                MessageRole::Assistant,
            )
        {
            continue;
        }
        if evals >= MAX_SELECT_EVALS {
            break;
        }
        evals += 1;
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
        if leading == MessageRole::User {
            known_user_leading = true;
        }
        let items = plan.items_for(candidate);
        if prefix_preservation::join_compatible(config.redeemer, candidate, leading)
            && prefix_preservation::validate_joined_response_groups(
                items,
                &delta,
                Some(&summary_probe),
            )
        {
            let candidate = *candidate;
            let items = items.to_vec();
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
    prepared.preserved_plan.step_downs = prepared.preserved_plan.step_downs.saturating_add(1);
    prepared
        .preserved_plan
        .candidates
        .retain(|candidate| candidate.until < current_until);
    let from = prepared.selection.from;
    let head = prepared.selection.source_head;
    let compaction = prepared.selection.compaction.clone();
    let summary_probe = summary_placeholder();
    let probe_indices = if prepared.preserved_plan.step_downs >= MAX_TOTAL_STEP_DOWNS {
        Vec::new()
    } else {
        step_down_probe_indices(prepared.preserved_plan.candidates.len())
    };
    let mut known_user_leading =
        prefix_preservation::delta_leading_role(&prepared.prefix) == MessageRole::User;
    let mut evals = 0usize;

    for index in probe_indices {
        let candidate = prepared.preserved_plan.candidates[index];
        if known_user_leading
            && !prefix_preservation::join_compatible(config.redeemer, &candidate, MessageRole::User)
        {
            continue;
        }
        if evals >= MAX_STEP_DOWN_EVALS {
            break;
        }
        evals += 1;
        let (delta, retained_users, tool_ledger_index) = summary_prefix(
            config,
            host,
            inbox,
            &compaction,
            Some(EventSeq::new(candidate.until)),
            from,
            head,
        )?;
        let leading = prefix_preservation::delta_leading_role(&delta);
        if leading == MessageRole::User {
            known_user_leading = true;
        }
        let items = prepared.preserved_plan.items_for(&candidate);
        if prefix_preservation::join_compatible(config.redeemer, &candidate, leading)
            && prefix_preservation::validate_joined_response_groups(
                items,
                &delta,
                Some(&summary_probe),
            )
        {
            let items = items.to_vec();
            prepared.preserved_plan.candidates.truncate(index + 1);
            prepared.preserved_plan.items.truncate(items.len());
            let tail_bytes = tail_bytes(prepared)?;
            prepared.selection.preserved_prefix_until = Some(candidate.until);
            prepared.preserved_prefix = items;
            prepared.prefix = delta;
            prepared.tool_ledger_index = tool_ledger_index;
            prepared.protected_minimum = super::rebuild_protected_minimum(
                &prepared.protected_minimum_seed,
                &prepared.prefix,
                retained_users,
                Some(candidate.until),
            );
            prepared.removed_bytes = prepared
                .base_removed_bytes
                .saturating_sub(candidate.kept_removable_bytes);
            prepared.retained_bytes = candidate
                .bytes
                .checked_add(tail_bytes)
                .ok_or(SummaryReadError::RetainedByteOverflow)?;
            return Ok(true);
        }
    }
    let (delta, retained_users, tool_ledger_index) =
        summary_prefix(config, host, inbox, &compaction, None, from, head)?;
    prepared.preserved_plan.candidates.clear();
    prepared.preserved_plan.items.clear();
    let tail_bytes = tail_bytes(prepared)?;
    prepared.selection.preserved_prefix_until = None;
    prepared.preserved_prefix.clear();
    prepared.prefix = delta;
    prepared.tool_ledger_index = tool_ledger_index;
    prepared.protected_minimum = super::rebuild_protected_minimum(
        &prepared.protected_minimum_seed,
        &prepared.prefix,
        retained_users,
        None,
    );
    prepared.removed_bytes = prepared.base_removed_bytes;
    prepared.retained_bytes = tail_bytes;
    Ok(true)
}

/// Whether committing this compaction leaves `InstructionHistory.initial`
/// (the leading `system` prompt) byte-identical. When active epoch updates
/// exist, `InstructionProjector` promotes them into `initial`, invalidating
/// both the KV cache prefix and Anthropic/Bedrock signed thinking replays. So
/// does the next epoch rearranging a prefix recorded before the layered layout.
fn instruction_baseline_stable<S: ExposedStore>(
    inbox: &Inbox<S>,
    session: &grapt_types::SessionId,
) -> bool {
    let has_instruction_events = inbox
        .store()
        .connection()
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM event
                WHERE aggregate_family = 'session' AND aggregate_id = ?1
                AND type LIKE 'session.instructions.updated.%'
            )",
            [session.as_str()],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(true);
    if !has_instruction_events {
        return true;
    }
    match grapt_session::instruction::InstructionService::history(inbox.store(), session) {
        Ok(None) => true,
        Ok(Some(history)) => {
            history.updates.is_empty()
                && history.skipped.is_empty()
                && history.initial.iter().any(|held| {
                    held.key.as_str() == PREFIX_LAYOUT_KEY && held.value == LAYERED_PREFIX
                })
        }
        Err(_) => false,
    }
}

/// Filter candidate boundaries up front so neither `select` nor `step_down`
/// can ever pick a prefix whose replayed `EffortUpdate`s differ from pre-compaction.
fn filter_effort_stable_candidates<S: ExposedStore>(
    inbox: &Inbox<S>,
    config: &RequestContextConfig<'_>,
    args: &SelectPrefixArgs<'_>,
    prefix_messages: &[grapt_session::AssistantMessage],
    plan: &mut PreservedPrefixPlan,
) {
    if plan.candidates.is_empty() {
        return;
    }
    let Some(target) = config
        .redeemer
        .filter(|target| target.effort_policy().updates())
    else {
        return;
    };
    let Ok(mut all_users) = inbox.promoted_messages_window(
        config.session,
        EventSeq::new(args.from),
        MAX_CONTINUATION_ROWS,
    ) else {
        plan.candidates.clear();
        plan.items.clear();
        return;
    };
    all_users.retain(|user| user.seq < args.context.ceiling);
    all_users.sort_by_key(|user| user.seq);
    let pre_efforts = if args.loaded.is_some() {
        &args.context.preserved.efforts
    } else {
        &args.context.efforts
    };
    plan.candidates.retain(|candidate| {
        let bound = args.context.ceiling.min(candidate.until);
        let users: Vec<_> = all_users
            .iter()
            .filter(|user| user.seq < bound)
            .cloned()
            .collect();
        let messages: Vec<_> = prefix_messages
            .iter()
            .filter(|message| message.opened_at_seq < candidate.until)
            .cloned()
            .collect();
        let (post_efforts, _) = crate::continuation::effort::updates_prefix(
            &users,
            &messages,
            candidate.until,
            Some(target),
        );
        let pre_slice: BTreeMap<u64, ReasoningEffort> = pre_efforts
            .iter()
            .filter(|(seq, _)| **seq < candidate.until)
            .map(|(seq, effort)| (*seq, *effort))
            .collect();
        pre_slice == post_efforts
    });
    let kept = plan.candidates.last().map_or(0, |c| c.item_count);
    plan.items.truncate(kept);
}

/// Halve the remaining candidate index on each step-down and probe geometrically
/// down to `0` so total `judged_summary` re-encodings stay bounded (`<= 4`).
fn step_down_probe_indices(len: usize) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    let mut indices = Vec::with_capacity(MAX_STEP_DOWN_EVALS);
    let mut current = len / 2;
    while indices.len() < MAX_STEP_DOWN_EVALS {
        indices.push(current);
        if current == 0 {
            break;
        }
        current /= 2;
    }
    if indices.last() != Some(&0) {
        if let Some(last) = indices.last_mut() {
            *last = 0;
        }
    }
    indices
}

fn summary_placeholder() -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role: MessageRole::Assistant,
        content: crate::continuation::retained_users::labelled_summary("summary", true),
    })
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
