//! A seat's recent history from `se history --newest --json`, kept to what a
//! reader follows: turns, tool steps, messages and session starts and stops.
//! Internal capture records are skipped; a field StateEngine did not record
//! drops its entry rather than inventing text.
use serde_json::Value;

/// Who wrote a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Assistant,
    User,
}

/// How a captured tool call ended, when it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolOutcome {
    Running,
    Succeeded,
    Failed,
    /// Ended some other way StateEngine names (cancelled, denied, …).
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SeatEntry {
    Turn {
        role: Role,
        text: String,
    },
    Tool {
        name: String,
        outcome: ToolOutcome,
    },
    /// Mail to or from the seat; `owner` marks the user's own.
    Message {
        from: String,
        owner: bool,
        text: String,
    },
    /// A session start or stop.
    System(String),
}

fn text_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter()
        .try_fold(value, |value, key| value.get(key))?
        .as_str()
        .filter(|text| !text.trim().is_empty())
}

fn turn(payload: &Value) -> Option<SeatEntry> {
    let text = text_at(payload, &["body", "text"])?;
    let role = match text_at(payload, &["role"]) {
        Some("user") => Role::User,
        _ => Role::Assistant,
    };
    Some(SeatEntry::Turn {
        role,
        text: text.to_owned(),
    })
}

fn tool(payload: &Value) -> Option<SeatEntry> {
    let metadata = payload.get("metadata")?;
    if text_at(metadata, &["kind"]) != Some("captured-tool") {
        return None;
    }
    let tool = metadata.get("captured_tool")?;
    let name = text_at(tool, &["tool", "Known"])
        .unwrap_or("tool")
        .to_owned();
    let outcome = match (text_at(tool, &["phase"]), text_at(tool, &["outcome"])) {
        (Some("Called"), _) => ToolOutcome::Running,
        (_, Some("Succeeded")) => ToolOutcome::Succeeded,
        (_, Some("Failed")) => ToolOutcome::Failed,
        _ => ToolOutcome::Other,
    };
    Some(SeatEntry::Tool { name, outcome })
}

fn message(event: &Value, payload: &Value) -> Option<SeatEntry> {
    let text = text_at(payload, &["body", "text"])
        .or_else(|| text_at(payload, &["body"]))
        .or_else(|| text_at(payload, &["text"]))?;
    let actor = event.get("actor");
    let owner = actor.and_then(|actor| text_at(actor, &["kind"])) == Some("owner");
    let from = actor
        .and_then(|actor| text_at(actor, &["name"]))
        .unwrap_or(if owner { "you" } else { "peer" })
        .to_owned();
    Some(SeatEntry::Message {
        from,
        owner,
        text: text.to_owned(),
    })
}

fn entry(event: &Value) -> Option<SeatEntry> {
    let payload = event.get("payload")?;
    match text_at(event, &["kind"])? {
        "session.turn" => turn(payload),
        "transcript.event" => tool(payload),
        "message.sent" | "message.received" => message(event, payload),
        "session.started" => Some(SeatEntry::System("Session started".into())),
        "session.stopped" => Some(SeatEntry::System("Session stopped".into())),
        _ => None,
    }
}

/// The page's entries oldest first. A tool call whose completion follows it
/// shows once, as completed.
pub(crate) fn entries(page: &Value) -> Vec<SeatEntry> {
    let events = page
        .get("items")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut entries: Vec<SeatEntry> = events.iter().rev().filter_map(entry).collect();
    let mut index = 0;
    while index < entries.len() {
        let called = matches!(
            &entries[index],
            SeatEntry::Tool {
                outcome: ToolOutcome::Running,
                ..
            }
        );
        let completed_next = entries[index + 1..]
            .iter()
            .find(|next| matches!(next, SeatEntry::Tool { .. }))
            .is_some_and(|next| match (&entries[index], next) {
                (
                    SeatEntry::Tool { name, .. },
                    SeatEntry::Tool {
                        name: next,
                        outcome,
                    },
                ) => name == next && *outcome != ToolOutcome::Running,
                _ => false,
            });
        if called && completed_next {
            entries.remove(index);
        } else {
            index += 1;
        }
    }
    entries
}
