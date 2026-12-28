//! Model context uses the owner's immutable epoch baseline and ordered deltas.
//! Copyright 2025 OpenAI (Apache-2.0).
//! Modified: typed durable instruction keys and sequences replace text matching.
use super::tool_epoch::{CURRENT, FROZEN, STATEENGINE};
use super::*;
use grapt_session::instruction::{InstructionChange, InstructionHistory, InstructionUpdate};
use std::collections::BTreeMap;

fn message(content: String) -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role: MessageRole::System,
        content,
    })
}

/// What the next instruction epoch adds to a request this one sends, as each
/// prefix mode carries it. The changes themselves wait for that epoch.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct NextEpoch {
    /// The update appended to a baseline that still holds the old values.
    update: Vec<CodexInputItem>,
    /// By how much each value outgrows the one it replaces in the prefix.
    growth: Vec<CodexInputItem>,
}

impl NextEpoch {
    fn new(held_back: &[InstructionChange], current: &BTreeMap<InstructionKey, String>) -> Self {
        let keep = visible(held_back, current);
        let held_back: Vec<_> = held_back
            .iter()
            .filter(|change| keep(change))
            .cloned()
            .collect();
        if held_back.is_empty() {
            return Self::default();
        }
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
            update: vec![changes(&held_back)],
            growth: growth.collect(),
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
    let initial_session_index = history
        .initial
        .iter()
        .filter(|instruction| {
            !instruction.value.is_empty() && !super::tool_epoch::metadata(instruction.key.as_str())
        })
        .position(|instruction| instruction.key.as_str() == "session/id");
    let initial = initial_messages(&history.initial);
    let mut current: BTreeMap<_, _> = history
        .initial
        .into_iter()
        .map(|instruction| (instruction.key, instruction.value))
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
    let next_epoch = NextEpoch::new(held_back, &current);
    let current_session_index = current
        .iter()
        .filter(|(key, value)| !value.is_empty() && !super::tool_epoch::metadata(key.as_str()))
        .position(|(key, _)| key.as_str() == "session/id");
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
    let current = current
        .into_iter()
        .filter(|(key, value)| !value.is_empty() && !super::tool_epoch::metadata(key.as_str()))
        .map(|(_, value)| {
            bytes = bytes
                .checked_add(value.len())
                .ok_or(InstructionsError::SizeOverflow)?;
            if bytes > MAX_INSTRUCTION_BYTES {
                return Err(InstructionsError::EffectiveBound);
            }
            Ok(message(value))
        })
        .collect::<Result<Vec<_>, InstructionsError>>()?;
    let mut current = current;
    current.extend(tool_update);
    Ok(PreparedInstructions {
        initial_session_index,
        current_session_index,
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
/// then the tool catalog when it differs from the frozen one.
fn initial_messages(
    initial: &[grapt_session::instruction::ResolvedInstruction],
) -> Vec<CodexInputItem> {
    let initial_frozen = initial
        .iter()
        .find(|instruction| instruction.key.as_str() == FROZEN)
        .map(|instruction| &instruction.value);
    let initial_catalog = initial
        .iter()
        .find(|instruction| instruction.key.as_str() == CURRENT)
        .filter(|instruction| Some(&instruction.value) != initial_frozen)
        .map(|instruction| message(super::tool_epoch::update(&instruction.value)));
    let mut messages: Vec<_> = initial
        .iter()
        .filter(|instruction| {
            !instruction.value.is_empty() && !super::tool_epoch::metadata(instruction.key.as_str())
        })
        .map(|instruction| {
            if instruction.key.as_str() == "session/id" {
                // Preserve the original text; native cache projection uses the typed index.
                message(instruction.value.clone())
            } else {
                message(format!(
                    "Instruction source {}:\n{}",
                    instruction.key.as_str(),
                    instruction.value
                ))
            }
        })
        .collect();
    messages.extend(initial_catalog);
    messages
}

/// Project held-back changes and journal deltas the same way. During an
/// upgrade the new header can replace both catalog records at once. Only
/// ordinary live changes (including a reversion to the old schema) need text.
fn visible(
    changes: &[InstructionChange],
    current: &BTreeMap<InstructionKey, String>,
) -> impl Fn(&InstructionChange) -> bool {
    fn entry(change: &InstructionChange) -> (&str, Option<&str>) {
        match change {
            InstructionChange::Value(value) => (value.key.as_str(), Some(&value.value)),
            InstructionChange::Removed { key } => (key.as_str(), None),
        }
    }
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

pub fn update(update: &InstructionUpdate) -> CodexInputItem {
    changes(&update.changes)
}

fn changes(changes: &[InstructionChange]) -> CodexInputItem {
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
    message(text)
}

impl PreparedInstructions {
    pub fn prefix(&self, epochs: bool, include_session: bool) -> Vec<CodexInputItem> {
        let (items, index) = if epochs {
            (&self.initial, self.initial_session_index)
        } else {
            (&self.current, self.current_session_index)
        };
        items
            .iter()
            .enumerate()
            .filter(|(position, _)| include_session || Some(*position) != index)
            .map(|(_, item)| item.clone())
            .collect()
    }

    /// What a request whose prefix is [`Self::prefix`] of `epochs` gains once
    /// a compaction begins the next epoch, for sizing the request it leaves:
    /// the update beside its history, then what its prefix grows by.
    pub fn next_epoch(&self, epochs: bool) -> (&[CodexInputItem], &[CodexInputItem]) {
        if epochs {
            (&self.next_epoch.update, &[])
        } else {
            (&[], &self.next_epoch.growth)
        }
    }

    /// The ancestor's initial identity is part of the inherited wire prefix.
    pub fn session_context(&self) -> Option<&str> {
        if let Some(context) = &self.standalone_child_context {
            return Some(context);
        }
        match self.initial.get(self.initial_session_index?)? {
            CodexInputItem::Message(message) => Some(&message.content),
            _ => None,
        }
    }

    /// The current session context that compaction promotes to the new baseline.
    pub fn current_session_context(&self) -> Option<&str> {
        if let Some(context) = &self.standalone_child_context {
            return Some(context);
        }
        match self.current.get(self.current_session_index?)? {
            CodexInputItem::Message(message) => Some(&message.content),
            _ => None,
        }
    }
}
