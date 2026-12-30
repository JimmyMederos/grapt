//! Place epoch annotations after promoted inputs in the already ordered
//! conversation. Never infer a prompt's position from its text.
use std::collections::{BTreeMap, BTreeSet};

use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::notice::turn_context::{self, Continuity, TurnDelta};
use grapt_types::{EventSeq, SessionId};

use super::{
    context_error, context_item_sizes, Bound, ContextBytes, ContextError, PlannedRecoveryContext,
};
use crate::continuation::rows::MAX_CONTEXT_ITEMS;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Positions {
    current: u64,
    ceiling: u64,
    bytes: ContextBytes,
    after: BTreeMap<u64, usize>,
}

impl Positions {
    pub(super) fn new(
        current: u64,
        ceiling: u64,
        bytes: ContextBytes,
        positioned: &[(Option<u64>, CodexInputItem)],
    ) -> Self {
        Self {
            current,
            ceiling,
            bytes,
            after: positioned
                .iter()
                .enumerate()
                .filter_map(|(index, (seq, item))| {
                    seq.filter(|seq| *seq <= current && super::user_input_item(item))
                        .map(|seq| (seq, index + 1))
                })
                .collect(),
        }
    }
}

/// Current observations, before subtracting what is already present.
#[derive(Default)]
pub struct Live {
    pub notices: Vec<String>,
    pub hooks: [Option<String>; 2],
    pub continuity: Option<String>,
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live").finish_non_exhaustive()
    }
}

impl Live {
    fn observation(&self) -> TurnDelta {
        let [session_start, prompt_submit] = self.hooks.clone();
        TurnDelta {
            notices: self.notices.clone(),
            session_start,
            prompt_submit,
            continuity: self.continuity.as_deref().map(Continuity::of),
        }
    }

    /// Exactly what the next epoch will need, even if this turn added nothing.
    pub fn items(&self) -> Vec<CodexInputItem> {
        render(&self.observation(), self.continuity.as_deref())
    }

    pub fn project(
        &self,
        connection: &rusqlite::Connection,
        session: &SessionId,
        history: &mut PlannedRecoveryContext,
    ) -> Result<Option<(EventSeq, TurnDelta)>, ContextError> {
        let positions = std::mem::take(&mut history.3.turns);
        let mut projection = Projection::new(history.0.len(), positions.bytes, self);
        turn_context::visit(connection, session, positions.ceiling, |prompt, delta| {
            if let Some(at) = positions.after.get(&prompt.value()) {
                projection.replay(*at, delta, self)?;
            }
            Ok::<_, ContextError>(())
        })?;
        let at = positions
            .after
            .get(&positions.current)
            .ok_or("current input has no turn context position")?;
        let pending = projection.finish(*at, history, self)?;
        Ok(pending.map(|delta| (EventSeq::new(positions.current), delta)))
    }
}

fn render(delta: &TurnDelta, continuity: Option<&str>) -> Vec<CodexInputItem> {
    let message = |role, content| CodexInputItem::Message(InputMessage { role, content });
    let mut items: Vec<_> = delta
        .notices
        .iter()
        .map(|text| message(MessageRole::System, text.clone()))
        .collect();
    if let Some(text) = continuity.filter(|_| delta.continuity.is_some()) {
        items.push(message(MessageRole::User, text.to_owned()));
    }
    for text in delta.session_start.iter().chain(&delta.prompt_submit) {
        items.push(message(MessageRole::User, text.clone()));
    }
    items
}

struct Projection {
    additions: BTreeMap<usize, Vec<CodexInputItem>>,
    bytes: ContextBytes,
    count: usize,
    pending: TurnDelta,
    last_hooks: [Option<String>; 2],
}

impl Projection {
    fn new(count: usize, bytes: ContextBytes, live: &Live) -> Self {
        Self {
            additions: BTreeMap::new(),
            bytes,
            count,
            pending: live.observation(),
            last_hooks: [None, None],
        }
    }

    fn replay(&mut self, at: usize, mut delta: TurnDelta, live: &Live) -> Result<(), ContextError> {
        self.pending
            .notices
            .retain(|notice| !delta.notices.contains(notice));
        // A stale digest has no content of its own. Only a live, exact
        // match can supply the bytes, once, at their original position.
        if delta.continuity == self.pending.continuity {
            self.pending.continuity = None;
        } else {
            delta.continuity = None;
        }
        let items = render(&delta, live.continuity.as_deref());
        for (last, next) in self
            .last_hooks
            .iter_mut()
            .zip([delta.session_start, delta.prompt_submit])
        {
            if next.is_some() {
                *last = next;
            }
        }
        self.add(at, items)
    }

    fn add(&mut self, at: usize, items: Vec<CodexInputItem>) -> Result<(), ContextError> {
        self.count += items.len();
        if self.count > MAX_CONTEXT_ITEMS {
            return Err(ContextError::over_items(Bound::Conversation, self.count));
        }
        self.bytes = items
            .iter()
            .map(context_item_sizes)
            .fold(self.bytes, ContextBytes::saturating_add);
        context_error::check_bytes(Bound::Conversation, self.bytes)?;
        self.additions.entry(at).or_default().extend(items);
        Ok(())
    }

    fn finish(
        mut self,
        at: usize,
        history: &mut PlannedRecoveryContext,
        live: &Live,
    ) -> Result<Option<TurnDelta>, ContextError> {
        if self.last_hooks[0] == self.pending.session_start {
            self.pending.session_start = None;
        }
        if self.last_hooks[1] == self.pending.prompt_submit {
            self.pending.prompt_submit = None;
        }
        let pending = !self.pending.is_empty();
        if pending {
            self.add(at, render(&self.pending, live.continuity.as_deref()))?;
        }
        history.4.extend(live.items());
        if !self.additions.is_empty() {
            merge(history, self.additions, self.count);
        }
        Ok(pending.then_some(self.pending))
    }
}

/// Move every origin together in a single pass. Insertions are after the
/// prompt (and its effort), before any background notice or response group.
fn merge(
    history: &mut PlannedRecoveryContext,
    mut additions: BTreeMap<usize, Vec<CodexInputItem>>,
    count: usize,
) {
    let (input, _, protected, indices, _) = history;
    let mut moved = Vec::with_capacity(input.len());
    let mut output = Vec::with_capacity(count);
    for (index, item) in input.drain(..).enumerate() {
        moved.push(output.len());
        output.push(item);
        if let Some(items) = additions.remove(&(index + 1)) {
            output.extend(items);
        }
    }
    *input = output;
    *protected = moved[*protected];
    let shift = |set: &mut BTreeSet<usize>| {
        *set = set.iter().map(|index| moved[*index]).collect();
    };
    shift(&mut indices.trimmable_failed_users);
    shift(&mut indices.shortened_retained_users);
    shift(&mut indices.retained_users);
    shift(&mut indices.mail);
    shift(&mut indices.recorded);
    shift(&mut indices.unknown_effects);
    shift(&mut indices.references);
    shift(&mut indices.verified_evidence);
    shift(&mut indices.generated_prefix);
    indices.summary = indices.summary.map(|index| moved[index]);
    // Active epoch annotations cannot precede its retained warm prefix.
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuation::rows::MAX_CONTEXT_BYTES;

    fn observations() -> Live {
        Live {
            notices: vec!["standing".to_owned()],
            hooks: [Some("start".to_owned()), Some("submit".to_owned())],
            continuity: Some("authorized".to_owned()),
        }
    }

    fn prompt(text: &str) -> CodexInputItem {
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: text.to_owned(),
        })
    }

    fn history() -> PlannedRecoveryContext {
        let mut history: PlannedRecoveryContext = (
            vec![prompt("first"), prompt("mail"), prompt("current")],
            None,
            2,
            super::super::PlannedHistoryIndices::default(),
            Vec::new(),
        );
        history.3.mail.insert(1);
        history
    }

    #[test]
    fn deltas_preserve_origins_and_charge_only_active_context_on_rebuild(
    ) -> Result<(), ContextError> {
        let old = observations();
        let mut live = observations();
        live.hooks[1] = Some("changed".to_owned());
        live.notices.push("another".to_owned());
        let mut plan = history();
        let mut projection = Projection::new(plan.0.len(), ContextBytes::default(), &live);
        projection.replay(1, old.observation(), &live)?;
        let delta = projection
            .finish(3, &mut plan, &live)?
            .ok_or("missing delta")?;
        assert_eq!(delta.notices, ["another"]);
        assert_eq!(delta.prompt_submit.as_deref(), Some("changed"));
        assert!(delta.session_start.is_none() && delta.continuity.is_none());
        assert_eq!(plan.0[1..5], old.items());
        assert_eq!(plan.3.mail, BTreeSet::from([5]));
        assert_eq!(plan.2, 6);
        assert_eq!(plan.0[6], prompt("current"));
        assert_eq!(plan.0[7..], render(&delta, None));
        assert_eq!(plan.4, live.items());

        let mut repeated = history();
        let mut projection = Projection::new(repeated.0.len(), ContextBytes::default(), &live);
        projection.replay(1, old.observation(), &live)?;
        projection.replay(3, delta, &live)?;
        assert!(projection.finish(3, &mut repeated, &live)?.is_none());
        assert_eq!(repeated.0, plan.0);
        Ok(())
    }

    #[test]
    fn stale_placement_cannot_supply_continuity_or_move_new_bytes_back() -> Result<(), ContextError>
    {
        for continuity in [None, Some("replacement".to_owned())] {
            let live = Live {
                continuity,
                ..observations()
            };
            let mut plan = history();
            let mut projection = Projection::new(plan.0.len(), ContextBytes::default(), &live);
            projection.replay(1, observations().observation(), &live)?;
            let delta = projection.finish(3, &mut plan, &live)?;
            assert!(!plan.0.contains(&prompt("authorized")));
            assert_eq!(delta.is_some(), live.continuity.is_some());
            if let Some(content) = live.continuity {
                assert_eq!(plan.0.last(), Some(&prompt(&content)));
            }
        }
        Ok(())
    }

    #[test]
    fn historical_annotations_participate_in_structural_capacity() {
        let live = observations();
        let full = ContextBytes {
            text: MAX_CONTEXT_BYTES,
            ..ContextBytes::default()
        };
        for (count, bytes) in [(1, full), (MAX_CONTEXT_ITEMS, ContextBytes::default())] {
            let mut projection = Projection::new(count, bytes, &live);
            let result = projection.replay(1, live.observation(), &live);
            assert!(matches!(result, Err(ContextError::Capacity(_))));
        }
    }
}
