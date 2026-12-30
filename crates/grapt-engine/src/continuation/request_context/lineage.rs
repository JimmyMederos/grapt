//! Preserve the inherited inputs and mark where the child's own task begins.

use std::collections::BTreeMap;

use grapt_provider::{CodexInputItem, InputMessage, MessageRole, ReasoningEffort};
use grapt_types::RequestContextIdentity;

use super::user_input_item;
use crate::continuation::retained_users;
use crate::continuation::rows::ReasoningOmission;
use crate::response_order::ResponseOrder;
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_types::{EventSeq, SessionId};

use super::{Conversation, RequestContextConfig};
use crate::continuation::context_error::ContextError;

pub(super) struct ForkLineage {
    /// The first local execution start of a fork; `u64::MAX` before one.
    pub(super) inherited_before: Option<u64>,
    pub(super) parent: Option<SessionId>,
    pub(super) child_input: Option<u64>,
}

pub(super) fn fork_lineage<S: ExposedStore>(
    config: &RequestContextConfig<'_>,
    inbox: &Inbox<S>,
) -> Result<ForkLineage, ContextError> {
    // Forks rebuild their instruction prefix and copied conversation positions.
    // Anthropic signatures bind to the original prefix, so inherited thinking
    // cannot continue it. Execution starts are never copied by the fork owner:
    // the first local start distinguishes inherited from the child's own state.
    let inherited_before = if grapt_session::SessionStore::over(inbox.store())
        .history_fork_origin(config.session)?
        != *config.session
    {
        let first: Option<i64> = inbox.store().connection().query_row(
            "SELECT (SELECT seq FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND type = 'session.execution.started.1' ORDER BY seq LIMIT 1)",
            [config.session.as_str()],
            |row| row.get(0),
        )?;
        Some(
            first
                .map(u64::try_from)
                .transpose()
                .map_err(ContextError::NegativeExecutionSequence)?
                .unwrap_or(u64::MAX),
        )
    } else {
        None
    };
    let parent = if inherited_before.is_some() {
        grapt_session::subagent::service::child_context_on(inbox.store(), config.session)?
            .map(|child| child.parent)
    } else {
        None
    };
    let child_input = match (parent.as_ref(), inherited_before) {
        (Some(_), Some(start)) => {
            let initial = inbox
                .original_promoted_input_before(config.session, EventSeq::new(start))?
                .ok_or("forked child execution has no initial promoted input")?;
            Some(
                inbox
                    .promoted_cursor(config.session, &initial)?
                    .ok_or("forked child's initial input has no promotion position")?,
            )
        }
        _ => None,
    };
    Ok(ForkLineage {
        inherited_before,
        parent,
        child_input,
    })
}

/// The subagent role boundary at the child's first local execution, when
/// that position is inside the read window and below the ceiling.
pub(super) fn push_subagent_boundary(
    config: &RequestContextConfig<'_>,
    conversation: &mut Conversation,
    lineage: &ForkLineage,
    ceiling: u64,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
) -> Result<(), ContextError> {
    let Some(boundary) = lineage.inherited_before.filter(|seq| {
        *seq < ceiling
            && from.is_none_or(|from| *seq >= from.value())
            && until.is_none_or(|until| *seq < until.value())
    }) else {
        return Ok(());
    };
    let Some(parent) = lineage.parent.as_ref() else {
        return Ok(());
    };
    // Place the role boundary beside the child's first task, after
    // inherited history. Its immutable execution position keeps the
    // child's own signed replay prefix stable on later requests.
    let role = if config.redeemer.is_some_and(|target| {
        target.family().is_anthropic()
            && !grapt_provider::supports_anthropic_system_updates(target.model())
    }) {
        MessageRole::User
    } else {
        MessageRole::System
    };
    conversation.push(
        boundary,
        CodexInputItem::Message(InputMessage {
            role,
            content: format!(
                "Session ID: {}\n\nYou are a newly spawned subagent of Session {parent}. The conversation before your first task is inherited parent history. The preceding parent turn and its spawn request are already fulfilled: the spawn was carried out by creating this child. Do not re-execute the parent turn or repeat its spawn, waits, or other instructions. Follow your separate child task and later messages addressed to you. Complete your work and report to your parent.",
                config.session,
            ),
        }),
    )
}

/// Durable verbatim prefix `[0..until)` carried ahead of a compaction's
/// boundary delta and summary (`scc-warm-prefix-v5`).
#[derive(Debug, Default)]
pub struct PreservedPrefixContext {
    pub until: Option<u64>,
    pub rows: Vec<(u64, CodexInputItem)>,
    pub response_order: ResponseOrder,
    pub efforts: BTreeMap<u64, ReasoningEffort>,
    /// Durable sequence numbers of unknown-effect notices carried inside the
    /// preserved prefix so `ContextProjection` protects them as generated items.
    pub unknown_notices: std::collections::BTreeSet<u64>,
    /// Preserved terminals shown as native outputs or factual notes.
    pub unknown_effects: std::collections::BTreeSet<u64>,
    /// The reasoning inside the prefix the request could not carry, if any.
    pub reasoning_omitted: Option<ReasoningOmission>,
}

#[derive(Debug)]
pub struct RequestContext {
    pub current_input: u64,
    pub child_input: Option<u64>,
    pub ceiling: u64,
    pub identity: Option<RequestContextIdentity>,
    pub preserved: PreservedPrefixContext,
    pub rows: Vec<(u64, CodexInputItem)>,
    pub response_order: ResponseOrder,
    pub efforts: BTreeMap<u64, ReasoningEffort>,
    pub summary: Option<String>,
    pub original_users: bool,
    /// A provider compaction's items, standing where `summary` would.
    pub provider: Vec<CodexInputItem>,
    /// Original user messages and deterministic tool facts before the cut.
    pub prefix: Vec<CodexInputItem>,
    /// How many leading items of `prefix` are durable user inputs; the tool
    /// ledger or facts digest after them is generated, with no durable
    /// message to retrieve whole.
    pub retained_users: usize,
    /// Durable sequence numbers of earlier oversized user inputs whose turn
    /// stopped only on an unusable summary (`compaction-failed`). Kept intact
    /// for normal request trimming, and eligible for last-resort trim omission
    /// without ever guessing at live steers.
    pub trimmable_failed_users: std::collections::BTreeSet<u64>,
    /// Durable sequence numbers of earlier failed inputs that a notice naming
    /// `read_history` stands for in `rows`.
    pub omitted_failed_users: std::collections::BTreeSet<u64>,
    /// Indices inside `prefix` whose text was shortened by `retained_users`,
    /// or replaced by a failed input's notice.
    pub shortened_retained_users: std::collections::BTreeSet<usize>,
    /// The recovery reference's index inside `prefix`, where one stands.
    pub reference: Option<usize>,
    /// The frozen verified evidence snapshot's index inside `prefix`, if present.
    pub verified_evidence: Option<usize>,
    /// Durable sequence numbers of the agent mail presented in `rows`.
    pub mail: std::collections::BTreeSet<u64>,
    /// Unknown-effect terminals shown in the uncompacted rows.
    pub unknown_effects: std::collections::BTreeSet<u64>,
    /// The first promoted user before the current input, which stands as the
    /// retained objective where no compaction retained one.
    pub first_user: Option<u64>,
    /// Compaction cut below which unknown effects are already consolidated
    /// into the single bounded uncertainty notice in `prefix`.
    pub consolidated_unknown_before: Option<u64>,
    /// The newest reasoning left out of `rows` for the replay bound.
    pub reasoning_omitted: Option<ReasoningOmission>,
}

/// Exact projected item indices tracked for overflow trimming and post-hook
/// retained-notice withdrawal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PlannedHistoryIndices {
    pub(super) turns: super::turn_context::Positions,
    pub turn_annotations: std::collections::BTreeSet<usize>,
    pub trimmable_failed_users: std::collections::BTreeSet<usize>,
    /// Users a generated notice shortened or replaced, which names
    /// `read_history` until the request as sent withdraws it.
    pub shortened_retained_users: std::collections::BTreeSet<usize>,
    /// The retained objectives: the users a compaction kept, or where none
    /// stands the first earlier user. Known by origin, never by their text.
    pub retained_users: std::collections::BTreeSet<usize>,
    /// The agent mail presented in durable history.
    pub mail: std::collections::BTreeSet<usize>,
    /// Tool exchanges carried as user-role records after a lens switch, which
    /// compaction removes like any other exchange.
    pub recorded: std::collections::BTreeSet<usize>,
    /// Terminal warnings carried by a native output or a cross-lens record.
    pub unknown_effects: std::collections::BTreeSet<usize>,
    /// The recovery reference a retained compaction placed, known by origin:
    /// assistant prose that opens as one does is never taken for it.
    pub references: std::collections::BTreeSet<usize>,
    /// Frozen verified evidence snapshot placed in `prefix`, eligible to shed
    /// before recovery references and summary on ultra-tight later turns.
    pub verified_evidence: std::collections::BTreeSet<usize>,
    /// Generated prefix items (tool ledger, consolidated uncertainty notice,
    /// facts digest, recovery reference, summary, boundary response start)
    /// that ordinary exchange dropping must never delete.
    pub generated_prefix: std::collections::BTreeSet<usize>,
    /// Exact projected index of the committed labelled summary, known by
    /// durable origin rather than text scanning.
    pub summary: Option<usize>,
    /// Exact count of leading items belonging to the preserved warm prefix
    /// (`0` when no warm prefix is active).
    pub preserved_prefix_items: usize,
    /// Unknown-effect notices with their durable sequence numbers, kept apart
    /// from generic overlay so pre-commit rebuilds filter out pre-cut notices
    /// already consolidated into the compaction boundary.
    pub unknown_notices: Vec<(u64, CodexInputItem)>,
    /// The newest reasoning the request leaves out for the replay bound.
    pub reasoning_omitted: Option<ReasoningOmission>,
}

/// Request items, each with the durable position it was read at, if any.
type Positioned = Vec<(Option<u64>, CodexInputItem)>;

impl RequestContext {
    /// Emit the leading verbatim durable region in exact wire order without
    /// consuming `self`, merging any uncompacted pre-cut unknown-effect notices
    /// BEFORE `ResponseOrder::emit_positioned` so nested unknown-effect notices
    /// never split a `[ToolCall, ToolOutput]` response group.
    pub(crate) fn emit_leading_positioned_with_notices(
        &self,
        extra_notices: Vec<(u64, CodexInputItem)>,
    ) -> Positioned {
        let mut child_started = false;
        if self.preserved.until.is_some() {
            // Preserved unknown-effect notices were merged before response ordering.
            emit_segment(
                self.preserved.rows.clone(),
                &self.preserved.response_order,
                &self.preserved.efforts,
                self.child_input,
                &mut child_started,
            )
        } else if self.summary.is_none() && self.provider.is_empty() {
            let mut rows = self.rows.clone();
            if !extra_notices.is_empty() {
                let existing: std::collections::BTreeSet<u64> =
                    rows.iter().map(|(seq, _)| *seq).collect();
                for (seq, notice) in extra_notices {
                    if !existing.contains(&seq) {
                        rows.push((seq, notice));
                    }
                }
                rows.sort_by_key(|(seq, _)| *seq);
            }
            emit_segment(
                rows,
                &self.response_order,
                &self.efforts,
                self.child_input,
                &mut child_started,
            )
        } else {
            Vec::new()
        }
    }

    /// [`Self::into_positioned_input`] as a planned request carries it: the
    /// current input's position, and the positions of its proven failed
    /// users before it, its retained objectives, its history mail, its
    /// recovery reference and its generated notices, each known by origin.
    pub(super) fn into_marked_input(
        mut self,
    ) -> (Positioned, Option<usize>, PlannedHistoryIndices) {
        let failed = std::mem::take(&mut self.trimmable_failed_users);
        let omitted = std::mem::take(&mut self.omitted_failed_users);
        let mail = std::mem::take(&mut self.mail);
        let preserved_unknown = std::mem::take(&mut self.preserved.unknown_notices);
        let mut unknown_effects = std::mem::take(&mut self.unknown_effects);
        unknown_effects.append(&mut self.preserved.unknown_effects);
        let (current, compacted) = (
            self.current_input,
            self.summary.is_some() || !self.provider.is_empty(),
        );
        let has_preserved = self.preserved.until.is_some();
        let first = self.first_user.filter(|_| !compacted || has_preserved);
        let recorded = self.recorded_sequences();
        let shortened = std::mem::take(&mut self.shortened_retained_users);
        let prefix_len = self.prefix.len();
        let retained_users_count = self.retained_users;
        let retained_in_prefix: Vec<usize> = (self.prefix.iter().take(retained_users_count))
            .enumerate()
            .filter(|(_, item)| super::user_input_item(item))
            .map(|(index, _)| index)
            .collect();
        let reference = self.reference;
        let verified_evidence = self.verified_evidence;
        let has_summary = self.summary.is_some();
        let reasoning_omitted = self.reasoning_omitted;
        let preserved_len = self.preserved_item_count();
        let boundary_start = usize::from(
            crate::continuation::prefix_preservation::boundary_needs_response_start(
                has_preserved,
                &self.prefix,
                has_summary,
            ),
        );
        let delta_start = preserved_len + boundary_start;
        let positioned = self.into_positioned_input();
        let mut generated_prefix: std::collections::BTreeSet<usize> =
            ((delta_start + retained_users_count)..(delta_start + prefix_len)).collect();
        if boundary_start == 1 {
            generated_prefix.insert(preserved_len);
        }
        let summary = has_summary.then_some(delta_start + prefix_len);
        if let Some(summary_index) = summary {
            generated_prefix.insert(summary_index);
        }
        let mut indices = PlannedHistoryIndices {
            shortened_retained_users: shortened
                .into_iter()
                .map(|index| delta_start + index)
                .collect(),
            retained_users: retained_in_prefix
                .into_iter()
                .map(|index| delta_start + index)
                .collect(),
            references: reference
                .map(|index| delta_start + index)
                .into_iter()
                .collect(),
            verified_evidence: verified_evidence
                .map(|index| delta_start + index)
                .into_iter()
                .collect(),
            generated_prefix,
            summary,
            preserved_prefix_items: preserved_len,
            reasoning_omitted,
            ..PlannedHistoryIndices::default()
        };
        let protected = positioned.iter().position(|(seq, _)| *seq == Some(current));
        for (index, (seq, item)) in positioned.iter().enumerate() {
            let Some(seq) = seq else { continue };
            if index < preserved_len && preserved_unknown.contains(seq) {
                indices.generated_prefix.insert(index);
                continue;
            }
            if (failed.contains(seq) || omitted.contains(seq))
                && protected.is_some_and(|at| index < at)
            {
                indices.trimmable_failed_users.insert(index);
            }
            if omitted.contains(seq) {
                indices.shortened_retained_users.insert(index);
            }
            // Response boundaries and effort updates can share a row's sequence.
            if unknown_effects.contains(seq)
                && matches!(
                    item,
                    CodexInputItem::ToolOutput { .. } | CodexInputItem::Message(_)
                )
            {
                indices.unknown_effects.insert(index);
            }
            if recorded.contains(seq) {
                indices.recorded.insert(index);
            } else if mail.contains(seq) {
                indices.mail.insert(index);
            } else if first == Some(*seq) && super::user_input_item(item) {
                indices.retained_users.insert(index);
            }
        }
        (positioned, protected, indices)
    }

    /// Terminal sequences replayed as factual notes in either history segment.
    fn recorded_sequences(&self) -> std::collections::BTreeSet<u64> {
        (self.preserved.rows.iter())
            .map(|(seq, _)| *seq)
            .filter(|seq| self.preserved.response_order.recorded(*seq))
            .chain(
                (self.rows.iter())
                    .map(|(seq, _)| *seq)
                    .filter(|seq| self.response_order.recorded(*seq)),
            )
            .collect()
    }

    fn preserved_item_count(&self) -> usize {
        if self.preserved.until.is_none() {
            return 0;
        }
        let child_in_preserved = self.child_input.is_some_and(|child| {
            self.preserved
                .rows
                .iter()
                .any(|(seq, item)| *seq == child && user_input_item(item))
        });
        self.preserved.rows.len()
            + self.preserved.response_order.boundaries()
            + self.preserved.efforts.len()
            + usize::from(child_in_preserved)
    }

    pub fn into_positioned_input(self) -> Vec<(Option<u64>, CodexInputItem)> {
        let mut child_started = false;
        let has_preserved = self.preserved.until.is_some();
        let needs_boundary_start =
            crate::continuation::prefix_preservation::boundary_needs_response_start(
                has_preserved,
                &self.prefix,
                self.summary.is_some(),
            );
        let mut input = if has_preserved {
            emit_segment(
                self.preserved.rows,
                &self.preserved.response_order,
                &self.preserved.efforts,
                self.child_input,
                &mut child_started,
            )
        } else {
            Vec::new()
        };
        if needs_boundary_start {
            input.push((None, CodexInputItem::AssistantResponseStart));
        }
        input.extend(self.prefix.into_iter().map(|item| (None, item)));
        if let Some(summary) = self.summary {
            input.push((
                None,
                CodexInputItem::Message(InputMessage {
                    role: MessageRole::Assistant,
                    content: retained_users::labelled_summary(&summary, self.original_users),
                }),
            ));
        }
        input.extend(self.provider.into_iter().map(|item| (None, item)));
        input.extend(emit_segment(
            self.rows,
            &self.response_order,
            &self.efforts,
            self.child_input,
            &mut child_started,
        ));
        input
    }
}

fn emit_segment(
    rows: Vec<(u64, CodexInputItem)>,
    response_order: &ResponseOrder,
    efforts: &BTreeMap<u64, ReasoningEffort>,
    child_input: Option<u64>,
    started: &mut bool,
) -> Positioned {
    let mut input = Vec::with_capacity(rows.len() + efforts.len());
    let mut items = response_order
        .emit_positioned(rows, efforts)
        .into_iter()
        .peekable();
    while let Some((seq, item)) = items.next() {
        // A forked child's turn starts before its prompt's effort update:
        // the update belongs to that turn, never to the inherited prefix.
        if !*started && child_input == Some(seq) {
            let opens = match &item {
                CodexInputItem::EffortUpdate(_) => items
                    .peek()
                    .is_some_and(|(next, next_item)| *next == seq && user_input_item(next_item)),
                other => user_input_item(other),
            };
            if opens {
                input.push((None, CodexInputItem::UserTurnStart));
                *started = true;
            }
        }
        input.push((Some(seq), item));
    }
    input
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoCalls;
    impl crate::response_order::CallPositions for NoCalls {
        fn sequence(&self, _: &grapt_types::ToolCallId) -> Option<EventSeq> {
            None
        }
    }

    fn compacted_context() -> Result<RequestContext, String> {
        let user = |text: String| {
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: text,
            })
        };
        let rows = vec![(7, user("now".into()))];
        let response_order = ResponseOrder::prepare(&rows, &[], &NoCalls, &BTreeMap::new())
            .map_err(|error| error.to_string())?;
        Ok(RequestContext {
            current_input: 7,
            child_input: None,
            ceiling: 8,
            identity: None,
            preserved: PreservedPrefixContext::default(),
            rows,
            response_order,
            efforts: BTreeMap::new(),
            summary: Some("summary".into()),
            original_users: true,
            provider: Vec::new(),
            prefix: vec![
                user("the objective".into()),
                user(format!("{}a settled call", retained_users::LEDGER_LABEL)),
            ],
            retained_users: 1,
            trimmable_failed_users: Default::default(),
            omitted_failed_users: Default::default(),
            shortened_retained_users: Default::default(),
            reference: None,
            verified_evidence: None,
            mail: Default::default(),
            unknown_effects: Default::default(),
            first_user: None,
            consolidated_unknown_before: None,
            reasoning_omitted: None,
        })
    }

    /// Only the durable users a compaction kept are retained objectives: the
    /// tool ledger generated after them stands for no durable message, so no
    /// projection promises `read_history` can retrieve it whole.
    #[test]
    fn a_generated_tool_ledger_is_no_retained_objective() -> Result<(), String> {
        let context = compacted_context()?;
        let (_, _, indices) = context.into_marked_input();
        assert_eq!(indices.retained_users, [0].into());
        Ok(())
    }

    #[test]
    fn evidence_follows_the_preserved_prefix_and_response_boundary() -> Result<(), String> {
        let mut context = compacted_context()?;
        context.preserved.until = Some(3);
        context.preserved.rows.push((1, context.prefix.remove(0)));
        context.retained_users = 0;
        context.prefix = vec![
            CodexInputItem::Message(InputMessage {
                role: MessageRole::Assistant,
                content: "reference".into(),
            }),
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: "frozen evidence".into(),
            }),
        ];
        context.reference = Some(0);
        context.verified_evidence = Some(1);
        let (items, _, indices) = context.into_marked_input();
        assert_eq!(indices.preserved_prefix_items, 1);
        assert_eq!(indices.references, [2].into());
        assert_eq!(indices.verified_evidence, [3].into());
        assert_eq!(indices.summary, Some(4));
        assert_eq!(indices.generated_prefix, [1, 2, 3, 4].into());
        assert!(
            matches!(&items[3].1, CodexInputItem::Message(m) if m.content == "frozen evidence")
        );
        Ok(())
    }
}
