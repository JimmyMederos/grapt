//! Place epoch annotations after promoted inputs in the already ordered
//! conversation. Never infer a prompt's position from its text.
use std::collections::{BTreeMap, BTreeSet};

use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::notice::turn_context::{self, Continuity, TurnDelta, Window};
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
    preserved: BTreeMap<u64, usize>,
    until: Option<u64>,
}

impl Positions {
    pub(super) fn new(
        current: u64,
        ceiling: u64,
        bytes: ContextBytes,
        positioned: &[(Option<u64>, CodexInputItem)],
        prefix_len: usize,
        until: Option<u64>,
    ) -> Self {
        let (preserved, after) = positioned
            .iter()
            .enumerate()
            .filter_map(|(index, (seq, item))| {
                seq.filter(|seq| *seq <= current && super::user_input_item(item))
                    .map(|seq| (seq, index + 1))
            })
            .partition(|(_, at)| *at <= prefix_len);
        Self {
            current,
            ceiling,
            bytes,
            after,
            preserved,
            until,
        }
    }
}

/// Include replayable annotations in the exact sequence and charge considered
/// by the warm-prefix planner. Continuity requires a fresh live authorization
/// and so cannot be part of a guaranteed verbatim region.
pub(crate) fn warm_prefix(
    connection: &rusqlite::Connection,
    session: &SessionId,
    positioned: &mut Vec<(Option<u64>, CodexInputItem)>,
    until: Option<u64>,
    ceiling: u64,
) -> Result<(Option<u64>, BTreeSet<usize>), ContextError> {
    let mut annotations = BTreeSet::new();
    let window = until.map_or(Window::Active(ceiling), Window::Preserved);
    let mut cap = None;
    let mut by_prompt = BTreeMap::<u64, Vec<CodexInputItem>>::new();
    let mut size = ContextBytes::default();
    let mut count = 0;
    turn_context::visit(connection, session, window, |prompt, delta| {
        let seq = prompt.value();
        if delta.continuity.is_some() {
            cap = Some(cap.map_or(seq, |old: u64| old.min(seq)));
        }
        let items = render(&delta, None);
        count += items.len();
        size = items
            .iter()
            .map(context_item_sizes)
            .fold(size, ContextBytes::saturating_add);
        if count > MAX_CONTEXT_ITEMS
            || context_error::check_bytes(Bound::Conversation, size).is_err()
        {
            cap = Some(0);
        } else {
            by_prompt.entry(seq).or_default().extend(items);
        }
        Ok::<_, ContextError>(())
    })?;
    if !by_prompt.is_empty() {
        let mut result = Vec::new();
        for (seq, item) in positioned.drain(..) {
            let anchored = seq
                .filter(|_| super::user_input_item(&item))
                .and_then(|seq| by_prompt.remove(&seq));
            result.push((seq, item));
            if let Some(items) = anchored {
                annotations.extend(result.len()..result.len() + items.len());
                result.extend(items.into_iter().map(|item| (seq, item)));
            }
        }
        *positioned = result;
    }
    Ok((cap, annotations))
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
            notice_state: None,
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
        if let Some(until) = positions.until {
            turn_context::visit(
                connection,
                session,
                Window::Preserved(until),
                |prompt, mut delta| {
                    if let Some(at) = positions.preserved.get(&prompt.value()) {
                        delta.continuity = None;
                        projection.replay(*at, delta, self)?;
                    }
                    Ok::<_, ContextError>(())
                },
            )?;
            projection.preserved = std::mem::take(&mut projection.additions);
        }
        turn_context::visit(
            connection,
            session,
            Window::Active(positions.ceiling),
            |prompt, delta| {
                if let Some(at) = positions.after.get(&prompt.value()) {
                    projection.replay(*at, delta, self)?;
                }
                Ok::<_, ContextError>(())
            },
        )?;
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
    preserved: BTreeMap<usize, Vec<CodexInputItem>>,
    last_notices: Vec<String>,
    bytes: ContextBytes,
    count: usize,
    pending: TurnDelta,
    last_hooks: [Option<String>; 2],
}

impl Projection {
    fn new(count: usize, bytes: ContextBytes, live: &Live) -> Self {
        Self {
            additions: BTreeMap::new(),
            preserved: BTreeMap::new(),
            last_notices: Vec::new(),
            bytes,
            count,
            pending: live.observation(),
            last_hooks: [None, None],
        }
    }

    fn replay(&mut self, at: usize, mut delta: TurnDelta, live: &Live) -> Result<(), ContextError> {
        if let Some(state) = delta.notice_state.take() {
            self.last_notices = state;
        } else if !delta.notices.is_empty() {
            // Original rows predate the explicit standing snapshot.
            self.last_notices.clone_from(&delta.notices);
        }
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
        self.pending
            .notices
            .retain(|notice| !self.last_notices.contains(notice));
        let removed = self
            .last_notices
            .iter()
            .any(|old| !live.notices.contains(old));
        if removed && self.pending.notices.is_empty() {
            self.pending.notices.push(if live.notices.is_empty() {
                "Previous standing warnings have been resolved.".to_owned()
            } else {
                let cleared: Vec<_> = self
                    .last_notices
                    .iter()
                    .enumerate()
                    .filter(|(_, old)| !live.notices.contains(old))
                    .map(|(i, _)| (i + 1).to_string())
                    .collect();
                format!(
                    "Resolved standing warnings from the previous set: {}.",
                    cleared.join(", ")
                )
            });
        }
        if !self.pending.notices.is_empty() {
            self.pending.notice_state = Some(live.notices.clone());
        }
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
        if !self.additions.is_empty() || !self.preserved.is_empty() {
            merge(history, self.preserved, self.additions, self.count);
        }
        Ok(pending.then_some(self.pending))
    }
}

/// Move every origin together in a single pass. Insertions are after the
/// prompt (and its effort), before any background notice or response group.
fn merge(
    history: &mut PlannedRecoveryContext,
    mut preserved: BTreeMap<usize, Vec<CodexInputItem>>,
    mut additions: BTreeMap<usize, Vec<CodexInputItem>>,
    count: usize,
) {
    let (input, _, protected, indices, _) = history;
    let prefix_len = indices.preserved_prefix_items;
    let mut moved = Vec::with_capacity(input.len());
    let mut output = Vec::with_capacity(count);
    for (index, item) in input.drain(..).enumerate() {
        moved.push(output.len());
        output.push(item);
        let source = if index < prefix_len {
            &mut preserved
        } else {
            &mut additions
        };
        if let Some(items) = source.remove(&(index + 1)) {
            if index < prefix_len {
                indices.preserved_prefix_items += items.len();
            }
            indices
                .turn_annotations
                .extend(output.len()..output.len() + items.len());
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

    #[test]
    fn notice_changes_compare_with_the_latest_set_including_resolution() -> Result<(), ContextError>
    {
        let mut previous = None;
        for notice in ["A", "B", "A", ""] {
            let live = Live {
                notices: (!notice.is_empty())
                    .then(|| notice.to_owned())
                    .into_iter()
                    .collect(),
                ..Live::default()
            };
            let mut plan = history();
            let mut projection = Projection::new(3, ContextBytes::default(), &live);
            if let Some(delta) = previous {
                projection.replay(1, delta, &live)?;
            }
            let next = projection
                .finish(3, &mut plan, &live)?
                .ok_or("missing change")?;
            if notice.is_empty() {
                assert!(next.notices[0].contains("resolved"));
            } else {
                assert_eq!(next.notices, [notice]);
            }
            previous = Some(next);
        }
        let mut plan = history();
        let live = Live::default();
        let mut projection = Projection::new(3, ContextBytes::default(), &live);
        projection.replay(1, previous.ok_or("missing resolution")?, &live)?;
        assert!(projection.finish(3, &mut plan, &live)?.is_none());
        Ok(())
    }

    #[test]
    fn active_positions_and_insertions_cannot_enter_the_preserved_prefix() {
        let mut plan = history();
        plan.3.preserved_prefix_items = 1;
        let rows: Vec<_> = plan
            .0
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, item)| (Some(i as u64), item))
            .collect();
        let positions = Positions::new(2, 3, ContextBytes::default(), &rows, 1, Some(1));
        assert!(!positions.after.contains_key(&0));
        assert_eq!(positions.preserved.get(&0), Some(&1));
        merge(
            &mut plan,
            BTreeMap::from([(1, vec![prompt("old")])]),
            BTreeMap::from([(1, vec![prompt("invalid")]), (3, vec![prompt("new")])]),
            5,
        );
        assert_eq!(plan.3.turn_annotations, BTreeSet::from([1, 4]));
        assert_eq!(plan.3.preserved_prefix_items, 2);
        assert_eq!(&plan.0[..2], [prompt("first"), prompt("old")]);
        assert!(!plan.0.contains(&prompt("invalid")));
    }
}
