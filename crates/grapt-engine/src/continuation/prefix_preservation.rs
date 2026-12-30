//! Acyclic planner for contiguous warm prefixes preserved across compaction.
//!
//! Selects the longest sequence-consistent, replay-valid leading prefix
//! `[0..prefix_end)` strictly below the compaction cut so post-compaction
//! requests keep wire bytes `[0..prefix_items.len())` identical to the
//! pre-compaction coding request and preserve KV-cache prefix eligibility.

use grapt_provider::{
    validate_preserved_prefix, validate_preserved_prefix_join, CodexInputItem, CompactionTarget,
    MessageRole, PrefixTailRole, PreservedPrefixSummary,
};
use grapt_session::AssistantMessage;

use super::admission;
use super::rows::{
    context_item_sizes, ContextBytes, MAX_CONTEXT_BYTES, MAX_CONTEXT_IMAGE_BYTES,
    MAX_CONTEXT_ITEMS, MAX_REASONING_REPLAY_BYTES, MAX_REQUEST_IMAGES,
};

/// Default share of the usable input budget a preserved warm prefix may occupy
/// (45%), leaving at least 55% for summary, boundary delta, retained tail, and
/// new work.
pub const DEFAULT_MAX_PREFIX_PERCENT: u64 = 45;

/// Hard ceiling on preserved items so the rebuilt request stays well within
/// [`MAX_CONTEXT_ITEMS`].
pub const MAX_PRESERVED_PREFIX_ITEMS: usize = MAX_CONTEXT_ITEMS / 2;

/// Hard ceiling on preserved text content bytes so the rebuilt request stays
/// well within [`MAX_CONTEXT_BYTES`].
pub const MAX_PRESERVED_PREFIX_BYTES: usize = MAX_CONTEXT_BYTES / 2;

/// Hard ceiling on preserved image payload bytes so the rebuilt request stays
/// well within [`MAX_CONTEXT_IMAGE_BYTES`].
pub const MAX_PRESERVED_PREFIX_IMAGE_BYTES: usize = MAX_CONTEXT_IMAGE_BYTES / 2;

/// Hard ceiling on the Responses reasoning a preserved prefix carries. A
/// request replays a bounded amount, oldest first, and leaves out the newest
/// once that is full: a prefix holding most of it would leave the reasoning
/// of the next steps no room.
pub const MAX_PRESERVED_REASONING_BYTES: usize = MAX_REASONING_REPLAY_BYTES / 2;

/// Minimum compacted middle bytes `[prefix_end..from)` required so preserving
/// a warm prefix never starves real summaries of progress.
pub const MIN_COMPACTED_MIDDLE_BYTES: usize = 2_048;

/// Deterministic budget bounds for warm prefix preservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefixBudget {
    pub max_units: usize,
    pub max_bytes: usize,
    pub max_image_bytes: usize,
    pub max_reasoning_bytes: usize,
    pub max_items: usize,
    pub min_compacted_bytes: usize,
}

impl PrefixBudget {
    /// Size the warm-prefix cap from the usable input window `history_bytes`
    /// and any small-window retention cap (`< 24K` windows).
    pub fn for_window(history_bytes: u64, small_window_cap: Option<usize>) -> Self {
        let share = history_bytes.saturating_mul(DEFAULT_MAX_PREFIX_PERCENT) / 100;
        let percent_units = usize::try_from(share).unwrap_or(usize::MAX);
        let max_units = match small_window_cap.filter(|cap| *cap < 2_048) {
            Some(cap) => percent_units.min(cap),
            None => percent_units,
        };
        Self {
            max_units,
            max_bytes: MAX_PRESERVED_PREFIX_BYTES,
            max_image_bytes: MAX_PRESERVED_PREFIX_IMAGE_BYTES,
            max_reasoning_bytes: MAX_PRESERVED_REASONING_BYTES,
            max_items: MAX_PRESERVED_PREFIX_ITEMS,
            min_compacted_bytes: MIN_COMPACTED_MIDDLE_BYTES,
        }
    }

    /// Whether a prefix of `items` items costing this much is over a limit.
    const fn exceeded(
        &self,
        units: usize,
        sizes: ContextBytes,
        reasoning: usize,
        items: usize,
    ) -> bool {
        units > self.max_units
            || sizes.text > self.max_bytes
            || sizes.images > self.max_image_bytes
            || sizes.image_count > MAX_REQUEST_IMAGES / 2
            || reasoning > self.max_reasoning_bytes
            || items > self.max_items
    }
}

/// The Responses reasoning `item` replays, in bytes.
fn reasoning_bytes(item: &CodexInputItem) -> usize {
    match item {
        CodexInputItem::ProviderReplay(replay) if replay.is_responses_reasoning() => {
            replay.byte_len()
        }
        _ => 0,
    }
}

/// One validated candidate boundary `[0..until)` inside the leading prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreservedPrefixCandidate {
    /// Exclusive durable upper sequence bound (`0 < until < compaction_cut`).
    pub until: u64,
    /// Prefix slice length inside [`PreservedPrefixPlan::items`].
    pub item_count: usize,
    /// Total content bytes of the preserved items.
    pub bytes: usize,
    /// Total admission units of the preserved items.
    pub units: usize,
    /// Bytes of `removed_bytes` that preserving `[0..until)` keeps verbatim.
    pub kept_removable_bytes: usize,
    /// Structural and role summary validated by `grapt-provider`.
    pub summary: PreservedPrefixSummary,
}

/// Ordered candidate warm-prefix boundaries, ascending by `until`.
#[derive(Debug, Default, Clone)]
pub struct PreservedPrefixPlan {
    pub candidates: Vec<PreservedPrefixCandidate>,
    pub items: Vec<CodexInputItem>,
    /// Cumulative pre-commit step-down attempts performed against this plan.
    pub step_downs: usize,
}

impl PreservedPrefixPlan {
    /// Exact emitted items for `candidate` (a prefix of [`Self::items`]).
    pub fn items_for(&self, candidate: &PreservedPrefixCandidate) -> &[CodexInputItem] {
        &self.items[..candidate.item_count.min(self.items.len())]
    }
}

/// Inputs to [`plan_preserved_prefix`].
#[derive(Debug)]
pub struct PrefixPlanInput<'a> {
    /// Leading durable conversation items in exact wire order.
    pub positioned: &'a [(Option<u64>, CodexInputItem)],
    /// Annotations count against all prefix limits, but are absent from
    /// the history rows used to calculate total_removable_bytes.
    pub turn_annotations: &'a std::collections::BTreeSet<usize>,
    /// Durable assistant messages covering the leading region.
    pub messages: &'a [AssistantMessage],
    /// Exclusive compaction cut `from`.
    pub compaction_cut: u64,
    /// Bytes removed at `compaction_cut` when no prefix is preserved.
    pub total_removable_bytes: usize,
    /// Sequence of the governing objective that must lie inside `[0..until)`.
    pub governing_objective_seq: u64,
    /// Sequence of the active current input (never counted in `removed_bytes`).
    pub current_seq: u64,
    /// Inclusive upper bound on `until` when chaining onto a prior compaction.
    /// `Some(0)` disables prefix preservation (prior compaction had no prefix).
    pub prior_prefix_cap: Option<u64>,
    /// Target model and protocol family for replay/join validation.
    pub target: Option<&'a CompactionTarget>,
    /// Budget limits for the preserved prefix.
    pub budget: PrefixBudget,
}

/// Errors while planning a preserved prefix.
#[derive(Debug, thiserror::Error)]
pub enum PrefixPlanError {
    #[error("preserved prefix charge failed: {0:?}")]
    ChargeFailed(grapt_types::ContextFailure),
    #[error("preserved prefix charge exceeds usize")]
    ChargeOutOfRange(#[source] std::num::TryFromIntError),
}

/// Compute all valid, sequence-consistent, replay-safe contiguous warm prefix
/// candidates `[0..until)` strictly below `compaction_cut`.
pub fn plan_preserved_prefix(
    input: &PrefixPlanInput<'_>,
) -> Result<PreservedPrefixPlan, PrefixPlanError> {
    let cap = input
        .prior_prefix_cap
        .map_or(input.compaction_cut, |p| p.min(input.compaction_cut))
        .min(input.current_seq);
    if cap == 0
        || input.governing_objective_seq >= cap
        || input.budget.max_units == 0
        || input.budget.max_bytes == 0
        || input.budget.max_items == 0
        || input.positioned.is_empty()
    {
        return Ok(PreservedPrefixPlan::default());
    }

    let suffix_min_seq = suffix_min_seqs(input.positioned);
    let raw_items: Vec<CodexInputItem> = input
        .positioned
        .iter()
        .map(|(_, item)| item.clone())
        .collect();

    let mut candidates = Vec::new();
    let mut prefix_max_seq: Option<u64> = None;
    let mut prefix_sizes = ContextBytes::default();
    let mut prefix_units = 0usize;
    let mut prefix_reasoning = 0usize;
    let mut kept_removable_bytes = 0usize;

    for (index, (seq, item)) in input.positioned.iter().enumerate() {
        let count = index + 1;
        if let Some(seq) = *seq {
            prefix_max_seq = Some(prefix_max_seq.map_or(seq, |max| max.max(seq)));
        }
        let item_sizes = context_item_sizes(item);
        let item_bytes = item_sizes.total();
        prefix_sizes = prefix_sizes.saturating_add(item_sizes);
        prefix_reasoning = prefix_reasoning.saturating_add(reasoning_bytes(item));
        let charge = admission::item_charge(item).map_err(PrefixPlanError::ChargeFailed)?;
        let item_units = usize::try_from(charge).map_err(PrefixPlanError::ChargeOutOfRange)?;
        prefix_units = prefix_units.saturating_add(item_units);
        if seq.is_some_and(|seq| seq != input.current_seq)
            && !input.turn_annotations.contains(&index)
            && !matches!(item, CodexInputItem::EffortUpdate(_))
        {
            kept_removable_bytes = kept_removable_bytes.saturating_add(item_bytes);
        }

        if input
            .budget
            .exceeded(prefix_units, prefix_sizes, prefix_reasoning, count)
        {
            break;
        }
        let Some(max_seq) = prefix_max_seq else {
            continue;
        };
        let Some(base_until) = max_seq.checked_add(1) else {
            break;
        };
        let Some(until) = resolve_clean_until(input.messages, base_until) else {
            continue;
        };
        let exceeds_cap = |seq: u64| seq >= input.compaction_cut || seq > cap;
        if exceeds_cap(until) {
            if exceeds_cap(base_until) {
                break;
            }
            continue;
        }
        // Require strict sequence separation so re-reading durable history over
        // `[0..until)` reproduces the exact same items with zero straddling rows.
        if until > suffix_min_seq[count] || input.governing_objective_seq >= until {
            continue;
        }
        let remaining_removed = input
            .total_removable_bytes
            .saturating_sub(kept_removable_bytes);
        if remaining_removed < input.budget.min_compacted_bytes || remaining_removed == 0 {
            continue;
        }
        let Ok(summary) = validate_preserved_prefix(&raw_items[..count], input.target) else {
            continue;
        };
        if !summary.has_user_input || !summary.has_completed_exchange {
            continue;
        }
        candidates.push(PreservedPrefixCandidate {
            until,
            item_count: count,
            bytes: prefix_sizes.total(),
            units: prefix_units,
            kept_removable_bytes,
            summary,
        });
    }

    let kept_len = candidates
        .last()
        .map_or(0, |candidate| candidate.item_count);
    let mut items = raw_items;
    items.truncate(kept_len);
    Ok(PreservedPrefixPlan {
        candidates,
        items,
        step_downs: 0,
    })
}

/// Whether `candidate` joins cleanly with the compaction boundary's first item
/// role (`delta_first_role`) under `target`'s protocol family.
pub fn join_compatible(
    target: Option<&CompactionTarget>,
    candidate: &PreservedPrefixCandidate,
    delta_first_role: MessageRole,
) -> bool {
    match target {
        Some(target) => {
            validate_preserved_prefix_join(target.family(), &candidate.summary, delta_first_role)
        }
        None => {
            !(candidate.summary.tail_role == PrefixTailRole::Assistant
                && delta_first_role == MessageRole::Assistant
                && candidate.summary.tail_has_reasoning)
        }
    }
}

/// Role of the first item in a compaction boundary delta (`User` for retained
/// users / tool ledger / uncertainty notice; `Assistant` when only the
/// recovery reference and summary follow).
pub fn delta_leading_role(delta_prefix: &[CodexInputItem]) -> MessageRole {
    match delta_prefix.first() {
        Some(CodexInputItem::Message(message)) => message.role,
        Some(CodexInputItem::ImageUser { .. }) => MessageRole::User,
        _ => MessageRole::Assistant,
    }
}

/// Whether emitting an explicit [`CodexInputItem::AssistantResponseStart`]
/// between the preserved prefix and an assistant-leading boundary delta is
/// required so a preserved prefix ending on `ToolOutput` never fails
/// `response_groups::validate`.
pub fn boundary_needs_response_start(
    preserved_non_empty: bool,
    delta_prefix: &[CodexInputItem],
    has_summary: bool,
) -> bool {
    preserved_non_empty
        && (!delta_prefix.is_empty() || has_summary)
        && delta_leading_role(delta_prefix) == MessageRole::Assistant
}

/// Validate that the joined `[preserved_prefix, (optional AssistantResponseStart),
/// delta_prefix, summary]` passes `grapt_provider::validate_response_groups`.
pub fn validate_joined_response_groups(
    preserved: &[CodexInputItem],
    delta_prefix: &[CodexInputItem],
    summary: Option<&CodexInputItem>,
) -> bool {
    let mut joined = Vec::with_capacity(
        preserved.len() + 1 + delta_prefix.len() + usize::from(summary.is_some()),
    );
    joined.extend_from_slice(preserved);
    if boundary_needs_response_start(!preserved.is_empty(), delta_prefix, summary.is_some()) {
        joined.push(CodexInputItem::AssistantResponseStart);
    }
    joined.extend_from_slice(delta_prefix);
    if let Some(summary) = summary {
        joined.push(summary.clone());
    }
    grapt_provider::validate_response_groups(&joined).is_ok()
}

fn suffix_min_seqs(positioned: &[(Option<u64>, CodexInputItem)]) -> Vec<u64> {
    let mut min_seq = vec![u64::MAX; positioned.len() + 1];
    for index in (0..positioned.len()).rev() {
        min_seq[index] = positioned[index]
            .0
            .map_or(min_seq[index + 1], |seq| seq.min(min_seq[index + 1]));
    }
    min_seq
}

/// Resolve the smallest clean exclusive sequence `until >= base_until` such
/// that every assistant message opened before `until` has all committed content
/// before `base_until` and its terminal event strictly before `until`, and no
/// later assistant message opens in `[base_until..until)`.
fn resolve_clean_until(messages: &[AssistantMessage], base_until: u64) -> Option<u64> {
    let mut until = base_until;
    for message in messages {
        if message.opened_at_seq >= base_until {
            continue;
        }
        message.terminal.as_ref()?;
        if let Some(content) = &message.content {
            if content.items().iter().any(|held| {
                held.committed
                    .as_ref()
                    .is_some_and(|position| position.seq >= base_until)
            }) {
                return None;
            }
        }
        if let Some(terminal) = &message.terminal_committed {
            until = until.max(terminal.seq.checked_add(1)?);
        }
    }
    // Ensure advancing `until` past a StepEnded terminal does not cross into a
    // subsequent assistant message opening.
    if messages
        .iter()
        .any(|message| message.opened_at_seq >= base_until && message.opened_at_seq < until)
    {
        return None;
    }
    Some(until)
}

#[cfg(test)]
mod tests;
