//! Request order follows assistant responses, not asynchronous commit order.
//! Raw rows retain their sequence numbers for compaction cuts and watermarks.

use std::collections::{BTreeMap, BTreeSet};

use grapt_provider::{CodexInputItem, MessageRole};
use grapt_session::history::AssistantMessage;
use grapt_types::{EventSeq, ToolCallId};

/// Originating content positions for rendered tool results.
pub trait CallPositions {
    /// Return the first retained call's durable sequence, if present.
    fn sequence(&self, call: &ToolCallId) -> Option<EventSeq>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    response: u64,
    result: bool,
    /// A result carried as a user-role record: after every tool result of its
    /// response, because those must directly follow their calls.
    recorded: bool,
    ordinal: u64,
    committed: u64,
}

/// Stable grouping of request items by their originating assistant response.
/// A request item whose durable response position cannot be found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OrderError {
    #[error("tool result has no originating response content")]
    OrphanResult,
    #[error("request item has no durable assistant response position")]
    Unpositioned,
    #[error("retried response has no committed content")]
    RetryWithoutContent,
}

#[derive(Debug)]
pub struct ResponseOrder(BTreeMap<u64, Position>);

impl ResponseOrder {
    /// Associate rendered request rows with durable assistant content.
    /// `recorded` maps the row of each user-role tool record to its call.
    pub fn prepare(
        rows: &[(u64, CodexInputItem)],
        messages: &[AssistantMessage],
        calls: &impl CallPositions,
        recorded: &BTreeMap<u64, u64>,
    ) -> Result<Self, OrderError> {
        let mut positions = BTreeMap::new();
        for (seq, item) in rows {
            let recorded_call = recorded.get(seq);
            if recorded_call.is_none()
                && (matches!(item, CodexInputItem::ImageUser { .. })
                    || matches!(item, CodexInputItem::Message(message) if message.role != MessageRole::Assistant))
            {
                continue;
            }
            let result_call = match item {
                CodexInputItem::ToolOutput { call, .. }
                | CodexInputItem::ImageToolOutput { call, .. } => Some(call),
                _ => None,
            };
            let content_seq = match result_call {
                Some(call) => calls
                    .sequence(call)
                    .ok_or(OrderError::OrphanResult)?
                    .value(),
                None => recorded_call.copied().unwrap_or(*seq),
            };
            let (message, content) = messages
                .iter()
                .find_map(|message| {
                    message.content.as_ref()?.items().iter().find_map(|held| {
                        (held.committed.as_ref()?.seq == content_seq).then_some((message, held))
                    })
                })
                .ok_or(OrderError::Unpositioned)?;
            // A pre-visibility retry reuses the Step's message opening, but
            // consumes a later request (including its recovered cue and mail).
            // Group its content after that request's context, preserving the
            // prefix signed by the attempt that actually supplied the content.
            let response = if message.attempt == message.usage_attempt {
                message.opened_at_seq
            } else {
                message
                    .content
                    .as_ref()
                    .into_iter()
                    .flat_map(|content| content.items())
                    .filter_map(|held| held.committed.as_ref().map(|position| position.seq))
                    .min()
                    .ok_or(OrderError::RetryWithoutContent)?
            };
            positions.insert(
                *seq,
                Position {
                    response,
                    result: result_call.is_some() || recorded_call.is_some(),
                    recorded: recorded_call.is_some(),
                    ordinal: content.item.ordinal().value(),
                    committed: *seq,
                },
            );
        }
        Ok(Self(positions))
    }

    /// Whether the row at `seq` is a tool exchange carried as a user-role
    /// record, known by origin and never by its text.
    pub fn recorded(&self, seq: u64) -> bool {
        self.0.get(&seq).is_some_and(|position| position.recorded)
    }

    /// Whether `message` has at least one surviving projected row in this order.
    pub fn contains_message(&self, message: &AssistantMessage) -> bool {
        let Some(content) = &message.content else {
            return false;
        };
        let response = if message.attempt == message.usage_attempt {
            message.opened_at_seq
        } else {
            let Some(min) = content
                .items()
                .iter()
                .filter_map(|held| held.committed.as_ref().map(|pos| pos.seq))
                .min()
            else {
                return false;
            };
            min
        };
        self.0.values().any(|pos| pos.response == response)
    }

    /// Take the reasoning a response would end on because the tool calls it led
    /// to are now records, and return its rows. Providers refuse an assistant
    /// message that ends in thinking, or reasoning without what it produced.
    /// Reasoning that visible output or a replayed call still follows stays.
    pub fn take_stranded_reasoning(&mut self, rows: &[(u64, CodexInputItem)]) -> BTreeSet<u64> {
        let mut ending: BTreeSet<u64> = (self.0.values())
            .filter(|position| position.recorded)
            .map(|position| position.response)
            .collect();
        let mut content: Vec<_> = rows
            .iter()
            .filter_map(|(seq, item)| Some((*self.0.get(seq)?, *seq, item)))
            .filter(|(position, _, _)| !position.result)
            .collect();
        content.sort_by_key(|(position, _, _)| std::cmp::Reverse(*position));
        let mut stranded = BTreeSet::new();
        for (position, seq, item) in content {
            let reasoning = match item {
                CodexInputItem::ProviderReplay(replay) => replay.is_reasoning(),
                CodexInputItem::CompatibleReasoning(_) => true,
                _ => false,
            };
            if !reasoning {
                ending.remove(&position.response);
            } else if ending.contains(&position.response) {
                stranded.insert(seq);
            }
        }
        self.0.retain(|seq, _| !stranded.contains(seq));
        stranded
    }

    /// Number of response boundary markers included in structural admission.
    pub fn boundaries(&self) -> usize {
        self.0
            .values()
            .filter(|position| !position.result)
            .map(|position| position.response)
            .collect::<BTreeSet<_>>()
            .len()
    }

    /// Keep each emitted item's originating durable position, including its
    /// response boundary and effort update, for request-local protection.
    pub fn emit_positioned(
        &self,
        mut rows: Vec<(u64, CodexInputItem)>,
        efforts: &BTreeMap<u64, grapt_provider::ReasoningEffort>,
    ) -> Vec<(u64, CodexInputItem)> {
        rows.sort_by_key(|(seq, _)| {
            self.0.get(seq).copied().unwrap_or(Position {
                response: *seq,
                result: false,
                recorded: false,
                ordinal: 0,
                committed: *seq,
            })
        });
        let mut input = Vec::with_capacity(rows.len() + self.boundaries() + efforts.len());
        let mut previous = None;
        let mut pending = efforts.iter().peekable();
        for (seq, item) in rows {
            let position = self.0.get(&seq);
            let order_seq = position.map_or(seq, |position| position.response);
            let opens_response = position.is_some_and(|position| !position.result);
            if !opens_response || previous != Some(order_seq) {
                while let Some((&effort_seq, &effort)) =
                    pending.next_if(|(&effort_seq, _)| effort_seq <= order_seq)
                {
                    input.push((effort_seq, CodexInputItem::EffortUpdate(effort)));
                }
            }
            if opens_response {
                if previous != Some(order_seq) {
                    input.push((seq, CodexInputItem::AssistantResponseStart));
                }
                previous = Some(order_seq);
            } else {
                previous = None;
            }
            input.push((seq, item));
        }
        for (&effort_seq, &effort) in pending {
            input.push((effort_seq, CodexInputItem::EffortUpdate(effort)));
        }
        input
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_provider::InputMessage;

    /// One response called a built-in, now a record, and an external tool that
    /// still replays as a call: the record must not split that call's result.
    #[test]
    fn a_recorded_exchange_follows_every_tool_result_of_its_response() {
        let row = |seq, role| {
            let content = String::new();
            (seq, CodexInputItem::Message(InputMessage { role, content }))
        };
        let position = |result, recorded, ordinal, committed| Position {
            response: 3,
            result,
            recorded,
            ordinal,
            committed,
        };
        let order = ResponseOrder(BTreeMap::from([
            (5, position(false, false, 1, 5)),
            (6, position(true, true, 0, 6)),
            (7, position(true, false, 1, 7)),
        ]));
        let rows = vec![
            row(6, MessageRole::User),
            row(5, MessageRole::Assistant),
            row(7, MessageRole::User),
            row(8, MessageRole::System),
        ];
        let sequence: Vec<_> = order
            .emit_positioned(rows, &BTreeMap::new())
            .into_iter()
            .filter(|(_, item)| !matches!(item, CodexInputItem::AssistantResponseStart))
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(sequence, [5, 7, 6, 8]);
        assert!(order.recorded(6) && !order.recorded(7));
    }

    #[test]
    fn mid_turn_and_tail_effort_updates_keep_earlier_prefix_immutable() {
        use grapt_provider::ReasoningEffort::{High, Low, Medium};
        let row = |seq, role| {
            (
                seq,
                CodexInputItem::Message(InputMessage {
                    role,
                    content: format!("m{seq}"),
                }),
            )
        };
        let pos = |response, result, committed| Position {
            response,
            result,
            recorded: false,
            ordinal: 0,
            committed,
        };
        let order = ResponseOrder(BTreeMap::from([
            (23, pos(22, false, 23)),
            (25, pos(22, true, 25)),
            (31, pos(30, false, 31)),
        ]));
        let step1_rows = vec![
            row(10, MessageRole::User),
            row(20, MessageRole::User),
            row(23, MessageRole::Assistant),
            row(25, MessageRole::User),
        ];
        let step1_efforts = BTreeMap::from([(10, Medium), (20, High), (100, Low)]);
        let step1: Vec<_> = order
            .emit_positioned(step1_rows.clone(), &step1_efforts)
            .into_iter()
            .map(|(_, item)| item)
            .collect();
        let mut step2_rows = step1_rows;
        step2_rows.push(row(31, MessageRole::Assistant));
        let step2_efforts = BTreeMap::from([(10, Medium), (20, High), (30, Low)]);
        let step2: Vec<_> = order
            .emit_positioned(step2_rows, &step2_efforts)
            .into_iter()
            .map(|(_, item)| item)
            .collect();
        assert_eq!(step1.last(), Some(&CodexInputItem::EffortUpdate(Low)));
        assert_eq!(&step2[..step1.len()], &step1[..]);
    }
}
