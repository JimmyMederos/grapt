//! One answer as a client's lines carry it: whole when it fits in one, else
//! its JSON text in parts that join to exactly what the service sent.

use serde::de::IgnoredAny;
use serde_json::{json, Value};

/// The most one answer's JSON text may take.
pub(super) const MAX_ANSWER_BYTES: usize = 32 * 1_024 * 1_024;

/// A service's answer, by whether one line carries it.
#[derive(Debug)]
pub(in crate::acp) enum Answer {
    Whole(Value),
    /// The body's JSON text, for [`super::held`] to hand out.
    Long(String),
}

/// A body as received, and how much JSON text it comes to, which is known
/// before any of that text is written.
#[derive(Debug)]
pub(in crate::acp) struct Body {
    bytes: Vec<u8>,
    /// Whether the body is JSON already. One that is not UTF-8 never is,
    /// whatever it would read as once its bytes were replaced.
    json: bool,
    encoded: usize,
}

impl Body {
    /// `None` when its JSON text is past what one answer may take.
    pub(in crate::acp) fn measured(bytes: Vec<u8>) -> Option<Self> {
        let json = std::str::from_utf8(&bytes)
            .is_ok_and(|text| serde_json::from_str::<IgnoredAny>(text).is_ok());
        let encoded = if json {
            bytes.len()
        } else {
            quoted_bytes(&bytes)
        };
        (encoded <= MAX_ANSWER_BYTES).then_some(Self {
            bytes,
            json,
            encoded,
        })
    }

    /// The most memory it takes while it is converted.
    pub(super) fn cost(&self) -> usize {
        let copied = if self.json { 0 } else { self.encoded };
        self.bytes.len().saturating_add(copied)
    }

    /// An empty body is `null`, and one that is not JSON a string of it.
    pub(in crate::acp) fn answer(self, status: u16, room: usize) -> Answer {
        if self.bytes.len() <= room {
            let value = if self.bytes.is_empty() {
                Some(Value::Null)
            } else if self.json {
                // Text a value cannot carry exactly goes as its text.
                serde_json::from_slice(&self.bytes).ok()
            } else {
                Some(String::from_utf8_lossy(&self.bytes).into())
            };
            let whole = value.map(|value| json!({"status": status, "body": value}));
            if let Some(whole) = whole.filter(|whole| whole.to_string().len() <= room) {
                return Answer::Whole(whole);
            }
        }
        Answer::Long(self.into_text())
    }

    fn into_text(self) -> String {
        if !self.json {
            return quoted(&self.bytes, self.encoded);
        }
        String::from_utf8(self.bytes)
            .unwrap_or_else(|refused| quoted(refused.as_bytes(), self.encoded))
    }
}

/// How long `bytes` are as a JSON string, each run that is not UTF-8 being
/// one U+FFFD.
fn quoted_bytes(bytes: &[u8]) -> usize {
    bytes.utf8_chunks().fold(2, |total, chunk| {
        let replaced = if chunk.invalid().is_empty() {
            0
        } else {
            char::REPLACEMENT_CHARACTER.len_utf8()
        };
        let valid = chunk.valid().chars().map(escaped);
        valid.fold(total + replaced, usize::saturating_add)
    })
}

/// `bytes` as a JSON string, written once into the room it was measured to need.
fn quoted(bytes: &[u8], encoded: usize) -> String {
    let mut text = String::with_capacity(encoded);
    text.push('"');
    for chunk in bytes.utf8_chunks() {
        for character in chunk.valid().chars() {
            match character {
                '"' => text.push_str("\\\""),
                '\\' => text.push_str("\\\\"),
                '\n' => text.push_str("\\n"),
                '\r' => text.push_str("\\r"),
                '\t' => text.push_str("\\t"),
                '\u{8}' => text.push_str("\\b"),
                '\u{c}' => text.push_str("\\f"),
                '\0'..='\u{1f}' => {
                    let code = u32::from(character);
                    text.push_str("\\u00");
                    text.extend([code >> 4, code & 15].map(|digit| {
                        char::from_digit(digit, 16).unwrap_or(char::REPLACEMENT_CHARACTER)
                    }));
                }
                other => text.push(other),
            }
        }
        if !chunk.invalid().is_empty() {
            text.push(char::REPLACEMENT_CHARACTER);
        }
    }
    text.push('"');
    text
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

    fn read(body: impl Into<Vec<u8>>, room: usize) -> Answer {
        match Body::measured(body.into()) {
            Some(body) => body.answer(200, room),
            None => panic!("a small body was refused"),
        }
    }

    #[test]
    fn an_answer_is_what_was_sent_even_when_it_is_empty_or_no_json() {
        let whole = |body: &str| match read(body, 4_096) {
            Answer::Whole(value) => value["body"].clone(),
            Answer::Long(text) => panic!("held {text}"),
        };
        assert_eq!(whole(""), Value::Null);
        assert_eq!(whole(r#"{"a":[1,null]}"#), json!({"a": [1, null]}));
        assert_eq!(whole("not\njson"), json!("not\njson"));
        // Within the room as sent, and past it once its envelope is added.
        for body in [format!("\"{}\"", "x".repeat(90)), "\u{1}".repeat(90)] {
            let Answer::Long(text) = read(body.clone(), 100) else {
                panic!("{body} fit");
            };
            let sent = serde_json::from_str(&body).unwrap_or(Value::String(body));
            assert!(serde_json::from_str::<Value>(&text).is_ok_and(|held| held == sent));
        }
        // JSON that no value can carry is its own text, not a string of it.
        let past = "1e999";
        assert!(matches!(read(past, 4_096), Answer::Long(text) if text == past));
    }

    /// Bytes that are not UTF-8 never become JSON by being replaced, and an
    /// answer says the same of them whole as in parts.
    #[test]
    fn a_body_that_is_not_utf8_is_a_string_however_it_is_carried() {
        for body in [
            &b"\"a\xff\""[..],
            b"{\"k\":\"\xf0\x9f\"}",
            b"\xff",
            b"a\n\xc3\x01",
        ] {
            let sent = Value::from(String::from_utf8_lossy(body));
            let Answer::Whole(whole) = read(body, 4_096) else {
                panic!("{body:?} was held");
            };
            assert_eq!(whole["body"], sent);
            let Answer::Long(text) = read(body, 0) else {
                panic!("{body:?} fit");
            };
            assert_eq!(text, sent.to_string());
        }
    }

    /// The text's size is exact before it is written, so a body that would
    /// outgrow the bound is refused while it is still only what was received.
    #[test]
    fn a_body_is_measured_before_its_text_is_written() {
        let every: String = (0..0x250).filter_map(char::from_u32).collect();
        let bytes = [every.as_bytes(), "漢🦀".as_bytes(), b"\xff\xfe\xe6\xbc z"].concat();
        let text = quoted(&bytes, quoted_bytes(&bytes));
        assert_eq!(
            text,
            Value::from(String::from_utf8_lossy(&bytes)).to_string()
        );
        assert_eq!(text.len(), quoted_bytes(&bytes));

        let most = (MAX_ANSWER_BYTES - 2) / 6;
        let held = Body::measured(vec![1; most]);
        let cost = held.as_ref().map(Body::cost);
        assert_eq!(cost, Some(most + 2 + most * 6));
        assert!(Body::measured(vec![1; most + 1]).is_none());
        // Within what the service may send, and past the bound only as text.
        assert!(Body::measured(vec![0xff; MAX_ANSWER_BYTES / 2]).is_none());
    }
}
