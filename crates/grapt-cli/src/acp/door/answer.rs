//! One answer as a client's lines carry it: whole when it fits in one, else
//! its JSON text in parts that join to exactly what the service sent.

use serde::de::IgnoredAny;
use serde_json::{json, Value};

/// A service's answer, by whether one line carries it.
#[derive(Debug)]
pub(in crate::acp) enum Answer {
    Whole(Value),
    /// The body's JSON text, for [`super::held`] to hand out.
    Long(String),
}

impl Answer {
    /// An empty body is `null`, and one that is not JSON a string of it.
    pub(in crate::acp) fn read(status: u16, body: Vec<u8>, room: usize) -> Self {
        if body.len() <= room {
            let value = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body)
                    .unwrap_or_else(|_| String::from_utf8_lossy(&body).into())
            };
            let whole = json!({"status": status, "body": value});
            if whole.to_string().len() <= room {
                return Self::Whole(whole);
            }
        }
        let text = String::from_utf8(body)
            .unwrap_or_else(|refused| String::from_utf8_lossy(refused.as_bytes()).into_owned());
        Self::Long(if serde_json::from_str::<IgnoredAny>(&text).is_ok() {
            text
        } else {
            Value::String(text).to_string()
        })
    }
}

/// One part of a long answer. `next` names the one after it, if there is one.
pub(super) fn part(status: u16, part: &str, next: Option<&str>) -> Value {
    json!({"status": status, "part": part, "next": next})
}

/// The most of `text` that `room` bytes hold once JSON escapes it, ending
/// where a character does.
pub(super) fn fitting(text: &str, room: usize) -> &str {
    let mut used = 0usize;
    let end = text.char_indices().find_map(|(at, character)| {
        used = used.saturating_add(escaped(character));
        (used > room).then_some(at)
    });
    end.and_then(|end| text.get(..end)).unwrap_or(text)
}

fn escaped(character: char) -> usize {
    match character {
        '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
        '\0'..='\u{1f}' => 6,
        _ => character.len_utf8(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A part is the most its room holds as JSON, and never splits a
    /// character, whatever the text is made of.
    #[test]
    fn a_part_fills_its_escaped_room_and_ends_between_characters() {
        let text = "a\"\\\n\r\t\u{8}\u{c}\u{1}\u{1f}\u{7f}é漢🦀z".repeat(3);
        for room in 6..=text.len() * 2 {
            let mut rest = text.as_str();
            let mut joined = String::new();
            while !rest.is_empty() {
                let part = fitting(rest, room);
                let encoded = Value::from(part).to_string().len() - 2;
                assert!(!part.is_empty() && encoded <= room, "{room}: {part:?}");
                let (_, after) = rest.split_at(part.len());
                if let Some(next) = after.chars().next() {
                    assert!(encoded + escaped(next) > room, "{room}: {part:?} is short");
                }
                joined.push_str(part);
                rest = after;
            }
            assert_eq!(joined, text, "{room}");
        }
    }

    #[test]
    fn an_answer_is_what_was_sent_even_when_it_is_empty_or_no_json() {
        let whole = |body: &str| match Answer::read(200, body.into(), 4_096) {
            Answer::Whole(value) => value["body"].clone(),
            Answer::Long(text) => panic!("held {text}"),
        };
        assert_eq!(whole(""), Value::Null);
        assert_eq!(whole(r#"{"a":[1,null]}"#), json!({"a": [1, null]}));
        assert_eq!(whole("not\njson"), json!("not\njson"));
        // Within the room as sent, and past it once its envelope is added.
        for body in [format!("\"{}\"", "x".repeat(90)), "\u{1}".repeat(90)] {
            let Answer::Long(text) = Answer::read(200, body.clone().into(), 100) else {
                panic!("{body} fit");
            };
            let sent = serde_json::from_str(&body).unwrap_or(Value::String(body));
            assert!(serde_json::from_str::<Value>(&text).is_ok_and(|held| held == sent));
        }
    }
}
