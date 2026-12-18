//! Preserve the inherited inputs and mark where the child's own task begins.

use std::collections::BTreeMap;

use grapt_provider::{CodexInputItem, InputMessage, MessageRole, ReasoningEffort};
use grapt_types::RequestContextIdentity;

use super::user_input_item;
use crate::continuation::retained_users;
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

/// The most Responses reasoning one request carries back. Items are kept
/// oldest first, so a request's reasoning prefix never changes; past the
/// bound a newer item is not replayed.
pub const MAX_REASONING_REPLAY_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub struct RequestContext {
    pub current_input: u64,
    pub child_input: Option<u64>,
    pub ceiling: u64,
    pub identity: Option<RequestContextIdentity>,
    pub rows: Vec<(u64, CodexInputItem)>,
    pub response_order: ResponseOrder,
    pub efforts: BTreeMap<u64, ReasoningEffort>,
    pub summary: Option<String>,
    pub original_users: bool,
    /// A provider compaction's items, standing where `summary` would.
    pub provider: Vec<CodexInputItem>,
    /// Original user messages and deterministic tool facts before the cut.
    pub prefix: Vec<CodexInputItem>,
    /// Durable sequence numbers of earlier oversized user inputs whose turn
    /// stopped only on an unusable summary (`compaction-failed`). Kept intact
    /// for normal request trimming, and eligible for last-resort trim omission
    /// without ever guessing at live steers.
    pub trimmable_failed_users: std::collections::BTreeSet<u64>,
    /// Indices inside `prefix` whose text was shortened by `retained_users`.
    pub shortened_retained_users: std::collections::BTreeSet<usize>,
}

/// Exact projected item indices tracked for overflow trimming and post-hook
/// retained-notice withdrawal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PlannedHistoryIndices {
    pub trimmable_failed_users: std::collections::BTreeSet<usize>,
    pub shortened_retained_users: std::collections::BTreeSet<usize>,
}

impl RequestContext {
    pub fn into_positioned_input(self) -> Vec<(Option<u64>, CodexInputItem)> {
        let mut input: Vec<_> = self.prefix.into_iter().map(|item| (None, item)).collect();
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
        let mut items = self
            .response_order
            .emit_positioned(self.rows, &self.efforts)
            .into_iter()
            .peekable();
        let mut started = false;
        while let Some((seq, item)) = items.next() {
            // A forked child's turn starts before its prompt's effort update:
            // the update belongs to that turn, never to the inherited prefix.
            if !started && self.child_input == Some(seq) {
                let opens = match &item {
                    CodexInputItem::EffortUpdate(_) => {
                        items.peek().is_some_and(|(next, next_item)| {
                            *next == seq && user_input_item(next_item)
                        })
                    }
                    other => user_input_item(other),
                };
                if opens {
                    input.push((None, CodexInputItem::UserTurnStart));
                    started = true;
                }
            }
            input.push((Some(seq), item));
        }
        input
    }
}
