//! What an ask tells its approver about each consequence.
//!
//! These rows sit in the ask's metadata, which every client reads under one
//! byte, name, and node budget. An ask that overruns it cannot be read, and so
//! cannot be answered. The ask's own `resources` always carry the full texts.
use super::consequences::PermissionConsequence;
use serde_json::{json, Value};

/// More consequences than this are shown as one row per action.
const MAX_ROWS: usize = 16;
/// JSON bytes the rows share, leaving room for the policy and the preview.
const MAX_SHOWN_BYTES: usize = 3_072;
/// Room for the words that replace what was cut.
const MARKER_BYTES: usize = 64;

/// One `{action, resource}` row per consequence, or one per action when there
/// are many. Long texts lose their middle and say how much is missing.
pub fn shown_consequences(items: &[PermissionConsequence]) -> Vec<Value> {
    let rows = if items.len() <= MAX_ROWS {
        items
            .iter()
            .map(|item| (item.action.as_str(), item.resource.clone()))
            .collect()
    } else {
        by_action(items)
    };
    let needed: usize = rows.iter().map(|(_, text)| encoded_len(text)).sum();
    let share = if needed <= MAX_SHOWN_BYTES {
        MAX_SHOWN_BYTES
    } else {
        MAX_SHOWN_BYTES / rows.len()
    };
    rows.into_iter()
        .map(|(action, text)| json!({"action": action, "resource": shorten(text, share)}))
        .collect()
}

fn by_action(items: &[PermissionConsequence]) -> Vec<(&str, String)> {
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for item in items {
        match groups.iter_mut().find(|(action, _)| *action == item.action) {
            Some((_, resources)) => resources.push(&item.resource),
            None => groups.push((&item.action, vec![&item.resource])),
        }
    }
    groups
        .into_iter()
        .map(|(action, resources)| match resources.as_slice() {
            [only] => (action, (*only).to_owned()),
            many => (action, format!("{} paths: {}", many.len(), many.join(", "))),
        })
        .collect()
}

fn shorten(text: String, budget: usize) -> String {
    if encoded_len(&text) <= budget {
        return text;
    }
    let half = budget.saturating_sub(MARKER_BYTES) / 2;
    let head = kept_bytes(text.chars(), half);
    let tail = text.len() - kept_bytes(text.chars().rev(), half);
    format!(
        "{} \u{2026} {} bytes not shown \u{2026} {}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

/// UTF-8 bytes of the leading characters whose JSON form fits `budget`.
fn kept_bytes(characters: impl Iterator<Item = char>, budget: usize) -> usize {
    characters
        .scan(0, |spent, character| {
            *spent += encoded_char(character);
            (*spent <= budget).then_some(character.len_utf8())
        })
        .sum()
}

fn encoded_len(text: &str) -> usize {
    text.chars().map(encoded_char).sum()
}

/// The most bytes one character can take inside a JSON string.
fn encoded_char(character: char) -> usize {
    match character {
        '"' | '\\' | '\n' | '\r' | '\t' => 2,
        control if control.is_ascii_control() => 6,
        other => other.len_utf8(),
    }
}
