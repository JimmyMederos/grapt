// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// Config normalization and explicit unbinding.
use super::*;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    keybindings: Overrides,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Overrides {
    leader: Option<String>,
    timeout_ms: Option<u64>,
    bindings: BTreeMap<String, Value>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Value {
    One(String),
    Many(Vec<String>),
    Disabled(bool),
}
impl Value {
    fn alternatives(&self) -> Result<Vec<&str>, BindingError> {
        match self {
            Self::Disabled(false) => Ok(Vec::new()),
            Self::Disabled(true) => Err(BindingError::DisableWithFalse),
            Self::One(text) if text.eq_ignore_ascii_case("none") => Ok(Vec::new()),
            Self::One(text) => Ok(vec![text]),
            Self::Many(rows) if rows.len() <= 8 => Ok(rows.iter().map(String::as_str).collect()),
            Self::Many(_) => Err(BindingError::TooManyAlternatives),
        }
    }
}
pub(super) fn load(root: &Path) -> Result<Bindings, SettingsError> {
    let path = root.join("tui.json");
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Bindings::default())
        }
        Err(source) => return Err(SettingsError::Open { path, source }),
    };
    let mut text = String::new();
    file.take(65_537)
        .read_to_string(&mut text)
        .map_err(SettingsError::Read)?;
    if text.len() > 65_536 {
        return Err(SettingsError::TooLarge);
    }
    parse(&text).map_err(|source| SettingsError::Invalid { path, source })
}

pub(super) fn parse(text: &str) -> Result<Bindings, BindingError> {
    let settings: Settings = serde_json::from_str(text)?;
    let raw = settings.keybindings;
    if raw.bindings.len() > crate::action_spec::SPECS.len() {
        return Err(BindingError::TooManyOverrides);
    }
    let mut bindings = Bindings::default();
    let leader = match raw.leader.as_deref() {
        Some(text) if text.eq_ignore_ascii_case("none") => None,
        Some(text) => Some(Stroke::parse(text)?),
        None => Some(Stroke {
            code: KeyCode::Char('x'),
            modifiers: KeyModifiers::CONTROL,
        }),
    };
    if leader.is_some_and(|key| !key.prefix_allowed() || key.reserved()) {
        return Err(BindingError::LeaderKey);
    }
    bindings.rows.retain_mut(|row| {
        if matches!(row.action, Action::Sessions | Action::SessionSlot(_)) {
            if let Some(leader) = leader {
                row.first = leader;
            } else {
                return false;
            }
        }
        true
    });
    if let Some(timeout) = raw.timeout_ms {
        if !(100..=10_000).contains(&timeout) {
            return Err(BindingError::Timeout);
        }
        bindings.timeout = Duration::from_millis(timeout);
    }
    let explicit: BTreeSet<_> = raw.bindings.keys().cloned().collect();
    for (name, value) in raw.bindings {
        apply_override(&mut bindings, leader, &name, value)?;
    }
    // New slot defaults must not invalidate an existing custom shortcut.
    let shadowed: Vec<_> = bindings
        .rows
        .iter()
        .filter(|row| {
            matches!(row.action, Action::SessionSlot(_)) && !explicit.contains(row.action.id())
        })
        .filter(|row| {
            bindings
                .rows
                .iter()
                .any(|other| explicit.contains(other.action.id()) && row.conflicts(other))
        })
        .map(|row| row.action)
        .collect();
    bindings.rows.retain(|row| !shadowed.contains(&row.action));
    for (index, row) in bindings.rows.iter().enumerate() {
        for other in &bindings.rows[index + 1..] {
            if row.conflicts(other) {
                return Err(BindingError::Conflict {
                    first: row.action.id(),
                    second: other.action.id(),
                    label: row.label(),
                });
            }
        }
    }
    Ok(bindings)
}

fn apply_override(
    bindings: &mut Bindings,
    leader: Option<Stroke>,
    name: &str,
    value: Value,
) -> Result<(), BindingError> {
    let action = crate::action_spec::SPECS
        .iter()
        .find(|spec| spec.action.id() == name)
        .map(|spec| spec.action)
        .ok_or_else(|| BindingError::UnknownAction(name.to_owned()))?;
    if action == Action::Connect {
        return Err(BindingError::FixedConnect);
    }
    bindings.rows.retain(|row| row.action != action);
    for text in value.alternatives()? {
        let text = text.replace("<leader>", "leader ");
        if text.len() > 128 {
            return Err(BindingError::TooLong);
        }
        let parts: Vec<_> = text.split_whitespace().take(3).collect();
        let (first, then) = match parts.as_slice() {
            ["leader", then] => (
                leader.ok_or(BindingError::LeaderDisabled)?,
                Some(Stroke::parse(then)?),
            ),
            [first] => (Stroke::parse(first)?, None),
            [first, then] => (Stroke::parse(first)?, Some(Stroke::parse(then)?)),
            _ => return Err(BindingError::ChordShape),
        };
        if !first.prefix_allowed() || first.reserved() || then.is_some_and(Stroke::reserved) {
            return Err(BindingError::ReservedStart);
        }
        if then.is_some_and(Stroke::cancels_chord) {
            return Err(BindingError::EscCompletion);
        }
        if !bindings
            .rows
            .iter()
            .any(|row| row.action == action && row.first == first && row.then == then)
        {
            bindings.rows.push(Binding {
                action,
                first,
                then,
            });
        }
    }
    Ok(())
}
