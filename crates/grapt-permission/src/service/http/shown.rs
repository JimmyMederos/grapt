//! What an ask tells its approver about each consequence.
//!
//! These rows sit in the ask's metadata, which every client reads under one
//! byte, name, and node budget. An ask that overruns it cannot be read, and so
//! cannot be answered. The ask's own `resources` always name every resource in
//! full, though not what happens to it.
use super::types::PermissionConsequence;
use serde_json::{json, Value};

/// More consequences than this are shown as one row per action.
const MAX_ROWS: usize = 16;
/// JSON bytes the rows' texts share, leaving room for the policy and preview.
const MAX_SHOWN_BYTES: usize = 3_072;
/// The most of those bytes one action name takes.
const MAX_ACTION_BYTES: usize = 96;
/// Room for the words that replace what was cut.
const MARKER_BYTES: usize = 64;

/// One `{action, resource}` row per consequence, or one per action when there
/// are many. What removes, moves, or replaces something, or leaves the
/// sandbox, comes first: a client may show only the start. Long texts lose
/// their middle and say how much is missing.
pub fn shown_consequences(items: &[PermissionConsequence]) -> Vec<Value> {
    let mut rows = if items.len() <= MAX_ROWS {
        items
            .iter()
            .map(|item| (item.action.clone(), item.resource.clone()))
            .collect()
    } else {
        by_action(items)
    };
    rows.sort_by_key(|(action, _)| !grave(action));
    fold_beyond(&mut rows, MAX_ROWS);
    for (action, _) in &mut rows {
        *action = shorten(action, MAX_ACTION_BYTES);
    }
    let actions: usize = rows.iter().map(|(action, _)| encoded_len(action)).sum();
    let share = fair_share(
        rows.iter().map(|(_, text)| encoded_len(text)).collect(),
        MAX_SHOWN_BYTES.saturating_sub(actions),
    );
    rows.into_iter()
        .map(|(action, text)| json!({"action": action, "resource": shorten(&text, share)}))
        .collect()
}

fn grave(action: &str) -> bool {
    crate::sandbox_amendment(action) || matches!(action, "fs.delete" | "fs.move" | "fs.overwrite")
}

fn by_action(items: &[PermissionConsequence]) -> Vec<(String, String)> {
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
            [only] => (action.to_owned(), (*only).to_owned()),
            many => (
                action.to_owned(),
                format!("{} paths: {}", many.len(), many.join(", ")),
            ),
        })
        .collect()
}

/// Keep at most `limit` rows; the last then names the actions of the rest.
fn fold_beyond(rows: &mut Vec<(String, String)>, limit: usize) {
    if rows.len() <= limit {
        return;
    }
    let rest: Vec<String> = rows
        .drain(limit.saturating_sub(1)..)
        .map(|(action, _)| action)
        .collect();
    rows.push((
        "also".to_owned(),
        format!("{} more actions: {}", rest.len(), rest.join(", ")),
    ));
}

/// The size to cut texts of these `sizes` to, so that they fit `budget`
/// together. Short ones stay whole and leave their room to the long ones.
fn fair_share(mut sizes: Vec<usize>, budget: usize) -> usize {
    sizes.sort_unstable();
    let mut left = budget;
    let mut waiting = sizes.len();
    for size in sizes {
        let share = left / waiting;
        if size > share {
            return share;
        }
        left -= size;
        waiting -= 1;
    }
    budget
}

/// `text` within `budget` JSON bytes, its middle replaced by a count when cut.
pub fn shorten(text: &str, budget: usize) -> String {
    if encoded_len(text) <= budget {
        return text.to_owned();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn items(count: usize, action: impl Fn(usize) -> String) -> Vec<PermissionConsequence> {
        (0..count)
            .map(|n| PermissionConsequence {
                action: action(n),
                resource: format!("/repo/{n}"),
            })
            .collect()
    }

    #[test]
    fn rows_stay_bounded_and_name_what_they_leave_out() {
        let each = shown_consequences(&items(16, |_| "fs.modify".into()));
        assert_eq!(each.len(), 16);
        let grouped = shown_consequences(&items(17, |_| "fs.modify".into()));
        assert_eq!(grouped.len(), 1);
        assert!(grouped[0]["resource"]
            .as_str()
            .is_some_and(|text| text.starts_with("17 paths: /repo/0, /repo/1,")));
        // Distinct and overlong actions, all of them characters JSON escapes.
        let hostile = shown_consequences(&items(128, |n| format!("{n}{}", "\u{1}".repeat(9_000))));
        assert_eq!(hostile.len(), 16);
        assert_eq!(hostile[15]["action"], "also");
        assert!(hostile[15]["resource"]
            .as_str()
            .is_some_and(|text| text.starts_with("113 more actions: ")));
        assert!(Value::from(hostile).to_string().len() < 5_000);
        assert_eq!(
            shorten(&"x".repeat(1_000), 164),
            format!(
                "{0} \u{2026} 900 bytes not shown \u{2026} {0}",
                "x".repeat(50)
            )
        );
    }

    #[test]
    fn a_removal_leads_and_stays_whole_beside_long_edits() {
        for edits in [15, 100] {
            let mut mixed = items(edits, |_| "fs.modify".into());
            for item in &mut mixed {
                item.resource.push_str(&"p".repeat(4_000));
            }
            let gone = format!("/repo/{}", "g".repeat(1_000));
            mixed.push(PermissionConsequence {
                action: "fs.delete".into(),
                resource: gone.clone(),
            });
            let shown = shown_consequences(&mixed);
            assert_eq!(shown[0]["action"], "fs.delete");
            if edits == 100 {
                assert_eq!(shown[0]["resource"], gone);
            }
        }
    }
}
