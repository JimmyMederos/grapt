//! Model context uses the owner's immutable epoch baseline and ordered deltas.
//! Copyright 2025 OpenAI (Apache-2.0).
//! Modified: typed durable instruction keys and sequences replace text matching.
use super::layout::{entry, message, runtime_context, Marks, PrefixLayout, PrefixShape, SESSION};
use super::tool_epoch::{CURRENT, FROZEN, STATEENGINE};
use super::*;
use grapt_session::instruction::{InstructionChange, InstructionHistory, InstructionUpdate};
use grapt_types::EventSeq;
use std::collections::BTreeMap;

/// What the next instruction epoch adds to a request this one sends, as each
/// prefix mode carries it. The changes themselves wait for that epoch.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct NextEpoch {
    /// The update appended to a baseline that still holds the old values.
    update: Vec<CodexInputItem>,
    /// By how much each value outgrows the one it replaces in the prefix.
    growth: Vec<CodexInputItem>,
    /// Whether it is the first to arrange its prefix in layers.
    layers: bool,
}

impl NextEpoch {
    fn new(
        held_back: &[InstructionChange],
        current: &BTreeMap<InstructionKey, String>,
        open: PrefixLayout,
    ) -> Self {
        // The record itself says nothing to the model, so look before the
        // filter below drops it.
        let layout = open.after(held_back);
        let layers = layout != open && layout == PrefixLayout::Layered;
        let keep = visible(held_back, current);
        let held_back: Vec<_> = held_back
            .iter()
            .filter(|change| keep(change))
            .cloned()
            .collect();
        let growth = held_back.iter().filter_map(|change| match change {
            InstructionChange::Value(next) => {
                let held = current.get(&next.key).map_or(0, String::len);
                (next.value.len() > held).then(|| {
                    // Only its size is read, so a cut inside a character
                    // counts the whole value.
                    let grown = next.value.get(held..).unwrap_or(&next.value);
                    message(grown.to_owned())
                })
            }
            InstructionChange::Removed { .. } => None,
        });
        Self {
            growth: growth.collect(),
            update: changes(&held_back, layout),
            layers,
        }
    }
}

/// `held_back` is what the open epoch does not take yet
/// ([`PreparedInstructions::next_epoch`]).
pub fn prepare(
    history: InstructionHistory,
    notices: [Option<String>; 3],
    held_back: &[InstructionChange],
) -> Result<PreparedInstructions, InstructionsError> {
    let baseline = history.initial;
    let mut current: BTreeMap<_, _> = baseline
        .iter()
        .map(|instruction| (instruction.key.clone(), instruction.value.clone()))
        .collect();
    let mut updates = Vec::new();
    for mut update in history.updates {
        let keep = visible(&update.changes, &current);
        for change in &update.changes {
            match change {
                InstructionChange::Value(instruction) => {
                    current.insert(instruction.key.clone(), instruction.value.clone());
                }
                InstructionChange::Removed { key } => {
                    current.remove(key);
                }
            }
        }
        update.changes.retain(keep);
        if !update.changes.is_empty() {
            updates.push(update);
        }
    }
    let layout = PrefixLayout::recorded(&current);
    let next_epoch = NextEpoch::new(held_back, &current, layout);
    let (initial, initial_marks) = initial_messages(&baseline, layout);
    let frozen = current
        .iter()
        .find(|(key, _)| key.as_str() == FROZEN)
        .map(|(_, value)| value);
    let frozen_tools = frozen
        .map(|value| super::tool_epoch::decode(value))
        .transpose()?;
    let mut tools = super::tool_epoch::SessionTools::frozen(frozen_tools);
    tools.stateengine = current
        .get(&key(STATEENGINE)?)
        .map(|value| super::tool_epoch::decode(value))
        .transpose()?;
    for change in held_back {
        match change {
            InstructionChange::Value(value) if value.key.as_str() == STATEENGINE => {
                tools.next_stateengine = Some(tool_epoch::decode(&value.value)?);
            }
            InstructionChange::Removed { key } if key.as_str() == STATEENGINE => {
                tools.next_stateengine = Some(Vec::new());
            }
            _ => {}
        }
    }
    let current_tools = current
        .iter()
        .find(|(key, _)| key.as_str() == CURRENT)
        .map(|(_, value)| value);
    let tool_update = current_tools
        .filter(|value| frozen != Some(*value))
        .map(|value| message(super::tool_epoch::update(value)));
    let mut bytes = tool_update.as_ref().map_or(0, |item| match item {
        CodexInputItem::Message(message) => message.content.len(),
        _ => 0,
    });
    let sources = current
        .iter()
        .filter(|(key, value)| !value.is_empty() && !super::tool_epoch::metadata(key.as_str()))
        .map(|(key, value)| {
            bytes = bytes
                .checked_add(value.len())
                .ok_or(InstructionsError::SizeOverflow)?;
            if bytes > MAX_INSTRUCTION_BYTES {
                return Err(InstructionsError::EffectiveBound);
            }
            Ok((key.as_str(), value.clone()))
        })
        .collect::<Result<Vec<_>, InstructionsError>>()?;
    let (current, current_marks) = layout.arrange(sources, tool_update);
    Ok(PreparedInstructions {
        layout,
        initial_marks,
        current_marks,
        standalone_child_context: None,
        next_epoch,
        tools,
        initial,
        current,
        updates,
        notices: notices.into_iter().flatten().map(message).collect(),
    })
}

/// The epoch baseline: each visible instruction as its own system message,
/// with the tool catalog when it differs from the frozen one.
fn initial_messages(
    initial: &[grapt_session::instruction::ResolvedInstruction],
    layout: PrefixLayout,
) -> (Vec<CodexInputItem>, Marks) {
    let initial_frozen = initial
        .iter()
        .find(|instruction| instruction.key.as_str() == FROZEN)
        .map(|instruction| &instruction.value);
    let initial_catalog = initial
        .iter()
        .find(|instruction| instruction.key.as_str() == CURRENT)
        .filter(|instruction| Some(&instruction.value) != initial_frozen)
        .map(|instruction| message(super::tool_epoch::update(&instruction.value)));
    let sources = initial
        .iter()
        .filter(|instruction| {
            !instruction.value.is_empty() && !super::tool_epoch::metadata(instruction.key.as_str())
        })
        .map(|instruction| {
            let key = instruction.key.as_str();
            let text = if key == SESSION {
                // Preserve the original text; native cache projection uses the typed index.
                instruction.value.clone()
            } else {
                format!("Instruction source {key}:\n{}", instruction.value)
            };
            (key, text)
        })
        .collect();
    layout.arrange(sources, initial_catalog)
}

/// Project held-back changes and journal deltas the same way. During an
/// upgrade the new header can replace both catalog records at once. Only
/// ordinary live changes (including a reversion to the old schema) need text.
fn visible(
    changes: &[InstructionChange],
    current: &BTreeMap<InstructionKey, String>,
) -> impl Fn(&InstructionChange) -> bool {
    let changed = |name| changes.iter().map(entry).find(|(key, _)| *key == name);
    let prior = |name| {
        current
            .iter()
            .find(|(key, _)| key.as_str() == name)
            .map(|(_, value)| value.as_str())
    };
    let migrating = changed(STATEENGINE).is_some() && prior(STATEENGINE).is_none();
    let frozen = changed(FROZEN);
    let reset = (migrating || frozen.is_some())
        && changed(CURRENT).is_some_and(|(_, value)| {
            value == frozen.map_or_else(|| prior(FROZEN), |(_, value)| value)
        });
    move |change| {
        let name = entry(change).0;
        !tool_epoch::metadata(name) || (name == CURRENT && !reset)
    }
}

/// One update as an epoch of `layout` sends it. A layered epoch keeps changed
/// runtime facts out of its instructions, as its prefix does, and sends them
/// after; an older one keeps the single System item it was cached under.
fn changes(changes: &[InstructionChange], layout: PrefixLayout) -> Vec<CodexInputItem> {
    let (facts, instructions): (Vec<_>, Vec<_>) = changes
        .iter()
        .partition(|change| layout.sends_apart(entry(change).0));
    let instructions = (!instructions.is_empty()).then(|| message(describe(&instructions)));
    let facts = (!facts.is_empty()).then(|| runtime_context(&describe(&facts)));
    instructions.into_iter().chain(facts).collect()
}

fn describe(changes: &[&InstructionChange]) -> String {
    let mut text = String::new();
    for change in changes {
        match change {
            InstructionChange::Value(instruction) => {
                if instruction.key.as_str() == CURRENT {
                    text.push_str(&super::tool_epoch::update(&instruction.value));
                    text.push_str("\n\n");
                    continue;
                }
                text.push_str(&format!(
                    "Instruction source {} replaces its previously supplied value:\n{}\n\n",
                    instruction.key.as_str(),
                    instruction.value
                ));
            }
            InstructionChange::Removed { key } => {
                text.push_str(&format!("Instruction source {} was removed; its previously supplied value no longer applies.\n\n", key.as_str()));
            }
        }
    }
    text
}

impl PreparedInstructions {
    pub fn prefix(&self, epochs: bool, shape: PrefixShape) -> Vec<CodexInputItem> {
        if epochs {
            shape.project(&self.initial, self.initial_marks)
        } else {
            shape.project(&self.current, self.current_marks)
        }
    }

    /// What a request whose prefix is [`Self::prefix`] of `epochs` gains once
    /// a compaction begins the next epoch, for sizing the request it leaves:
    /// the update beside its history, then what its prefix grows by.
    /// A first layered prefix also grows by its `shape`'s framing.
    pub fn next_epoch(
        &self,
        epochs: bool,
        shape: PrefixShape,
    ) -> (&[CodexInputItem], Vec<CodexInputItem>) {
        let next = &self.next_epoch;
        let framing = shape.layered_framing().filter(|_| next.layers);
        if epochs {
            (&next.update, framing.into_iter().collect())
        } else {
            (&[], next.growth.iter().cloned().chain(framing).collect())
        }
    }

    /// The open epoch's updates, each item at its update's durable position.
    pub fn update_items(&self) -> Vec<(EventSeq, CodexInputItem)> {
        let at = |update: &InstructionUpdate| {
            let seq = update.seq;
            let items = changes(&update.changes, self.layout);
            items.into_iter().map(move |item| (seq, item))
        };
        self.updates.iter().flat_map(at).collect()
    }

    /// The ancestor's initial identity is part of the inherited wire prefix.
    pub fn session_context(&self) -> Option<&str> {
        if let Some(context) = &self.standalone_child_context {
            return Some(context);
        }
        match self.initial.get(self.initial_marks.session?)? {
            CodexInputItem::Message(message) => Some(&message.content),
            _ => None,
        }
    }

    /// The current session context that compaction promotes to the new baseline.
    pub fn current_session_context(&self) -> Option<&str> {
        if let Some(context) = &self.standalone_child_context {
            return Some(context);
        }
        match self.current.get(self.current_marks.session?)? {
            CodexInputItem::Message(message) => Some(&message.content),
            _ => None,
        }
    }
}
