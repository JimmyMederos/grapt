//! One answer as a client's lines carry it: whole when it fits in one, else
//! its JSON text in parts that join to exactly what the service sent.

use serde::de::{DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{json, value::RawValue, Value};

/// The most one answer's JSON text may take.
pub(super) const MAX_ANSWER_BYTES: usize = 32 * 1_024 * 1_024;

/// A service's answer, by whether one line carries it.
#[derive(Debug)]
pub(in crate::acp) enum Answer {
    /// The whole result as JSON text. No value is built of it, which for many
    /// small elements would be far larger than what was sent.
    Whole(Box<RawValue>),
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
    /// `None` when its JSON text is past what one answer may take. An empty
    /// body is `null`, and one that is not JSON a string of it.
    pub(in crate::acp) fn measured(mut bytes: Vec<u8>) -> Option<Self> {
        if bytes.is_empty() {
            bytes.extend_from_slice(b"null");
        }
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

    /// The most memory it takes while it is converted for a line with `room`:
    /// what was received, its text where that is not the same, and for one that
    /// may go whole the line and what checking it copies.
    pub(super) fn cost(&self, room: usize) -> usize {
        let copies = match (self.encoded <= room, self.json) {
            (true, _) => 2,
            (false, true) => 0,
            (false, false) => 1,
        };
        let copied = self.encoded.saturating_mul(copies);
        self.bytes.len().saturating_add(copied)
    }

    pub(in crate::acp) fn answer(self, status: u16, room: usize) -> Answer {
        // JSON a reader of the line could refuse goes in parts, as its text.
        let whole = self.encoded <= room && (!self.json || Readable::in_a_line(&self.bytes));
        let text = self.into_text();
        whole
            .then(|| in_one_line(status, &text, room))
            .flatten()
            .map_or(Answer::Long(text), Answer::Whole)
    }

    fn into_text(self) -> String {
        if !self.json {
            return quoted(&self.bytes, self.encoded);
        }
        String::from_utf8(self.bytes)
            .unwrap_or_else(|refused| quoted(refused.as_bytes(), self.encoded))
    }
}

/// The result carrying the JSON `text` whole, unless it is past `room`. A line
/// ends at the first newline, so the space between tokens is left out.
fn in_one_line(status: u16, text: &str, room: usize) -> Option<Box<RawValue>> {
    let status = format!(",\"status\":{status}}}");
    let mut line = String::with_capacity(text.len() + status.len() + 8);
    line.push_str("{\"body\":");
    let (mut quoted, mut escaping) = (false, false);
    line.extend(text.chars().filter(|character| {
        let space = !quoted && matches!(character, ' ' | '\n' | '\r' | '\t');
        quoted ^= *character == '"' && !escaping;
        escaping = quoted && *character == '\\' && !escaping;
        !space
    }));
    line.push_str(&status);
    if line.len() > room {
        return None;
    }
    RawValue::from_string(line).ok()
}

/// The arrays and objects a JSON reader follows into one another, as
/// `serde_json` bounds it, and those a line has around a body: its own object
/// and its `result`.
const MAX_LEVELS: u8 = 127;
const LINE_LEVELS: u8 = 2;

/// JSON that reads as a value, seen an element at a time and kept nowhere:
/// what [`IgnoredAny`] passes over can still be a number or an escape no
/// value holds, or nest deeper than one may.
#[derive(Clone, Copy)]
struct Readable {
    /// How many more arrays and objects may open within one another.
    levels: u8,
}

impl Readable {
    /// Whether the JSON `body` still reads inside the line that carries it.
    fn in_a_line(body: &[u8]) -> bool {
        let levels = MAX_LEVELS - LINE_LEVELS;
        let mut body = serde_json::Deserializer::from_slice(body);
        Self { levels }.deserialize(&mut body).is_ok()
    }

    /// What an array or object may hold, unless it is itself too deep.
    fn within<E: Error>(self) -> Result<Self, E> {
        let levels = self.levels.checked_sub(1);
        levels
            .map(|levels| Self { levels })
            .ok_or_else(|| E::custom("nested too deep for a line"))
    }
}

impl<'de> DeserializeSeed<'de> for Readable {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Readable {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut elements: A) -> Result<(), A::Error> {
        let within = self.within()?;
        while elements.next_element_seed(within)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<(), A::Error> {
        let within = self.within()?;
        while entries.next_entry_seed(within, within)?.is_some() {}
        Ok(())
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

    fn body_of(line: &RawValue) -> Value {
        let whole: Value = serde_json::from_str(line.get()).unwrap_or_default();
        assert_eq!(whole["status"], 200, "{line}");
        whole["body"].clone()
    }

    #[test]
    fn an_answer_is_what_was_sent_even_when_it_is_empty_or_no_json() {
        let whole = |body: &str| match read(body, 4_096) {
            Answer::Whole(line) => body_of(&line),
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
        let deep = "[".repeat(200) + &"]".repeat(200);
        for past in ["1e999", "{\"a\":\"\\ud800\"}", &deep] {
            assert!(matches!(read(past, 4_096), Answer::Long(text) if text == past));
        }
    }

    /// Nothing between tokens could end the line early or is counted in it,
    /// and nothing within a string is touched.
    #[test]
    fn a_whole_answer_is_one_line_however_it_was_laid_out() {
        let laid_out = "{\r\n\t\"a \\\" b\" : [ 1 , \"c\\\\\" , \" d \" ] ,\n \"e\" : 2.50 }\n";
        let Answer::Whole(line) = read(laid_out, 4_096) else {
            panic!("it was held");
        };
        let packed = r#"{"body":{"a \" b":[1,"c\\"," d "],"e":2.50},"status":200}"#;
        assert_eq!(line.get(), packed);
    }

    /// A line adds its own object and its `result` to what a body nests, and
    /// the whole of it must still read.
    #[test]
    fn a_body_goes_whole_only_where_its_line_still_reads() {
        let nested: [(&str, &str, &str); 3] = [
            ("[", "", "]"),
            (r#"{"a":"#, "1", "}"),
            (r#"[{"a":"#, "1", "}]"),
        ];
        for (open, within, close) in nested {
            let opened = open.matches(['[', '{']).count();
            for depth in [125, 126, 127] {
                // A pair opens two levels, so an odd depth takes one more.
                let (pairs, odd) = (depth / opened, depth % opened);
                let (before, after) = ("[".repeat(odd), "]".repeat(odd));
                let (open, close) = (open.repeat(pairs), close.repeat(pairs));
                let body = format!("{before}{open}{within}{close}{after}");
                let reads = serde_json::from_str::<Value>(&body).is_ok();
                assert!(reads, "{depth} levels do not read alone");
                match read(body.clone(), 4_096) {
                    Answer::Whole(result) => {
                        assert_eq!(depth, 125, "{body}");
                        let id = crate::acp::wire::RpcId::Signed(1);
                        let result = crate::acp::wire::Reply::Text(result);
                        let frame = crate::acp::wire::Frame::success(&id, result);
                        let line = serde_json::to_string(&frame).unwrap_or_default();
                        let told = serde_json::from_str::<Value>(&line);
                        let sent = serde_json::from_str::<Value>(&body);
                        let told = told.map(|told| told["result"]["body"].clone());
                        assert!(told.is_ok_and(|told| sent.is_ok_and(|sent| told == sent)));
                    }
                    Answer::Long(text) => {
                        assert!(depth > 125, "{depth} levels were held");
                        assert_eq!(text, body);
                    }
                }
            }
        }
    }

    /// Many small elements cost what their text does: no tree is built of
    /// them, and a line is filled to its last byte.
    #[test]
    fn a_dense_array_fills_a_line_and_costs_no_more_than_its_text() {
        let room = crate::acp::transport::FRAME_BYTES;
        let envelope = r#"{"body":,"status":200}"#.len();
        let elements = (room - envelope - 1) / 2;
        let dense = |elements: usize| format!("[{}]", vec!["1"; elements].join(","));
        let body = dense(elements);
        let measured = Body::measured(body.clone().into_bytes());
        let cost = measured.as_ref().map(|body| body.cost(room));
        assert_eq!(cost, Some(body.len() * 3));
        let Some(Answer::Whole(line)) = measured.map(|body| body.answer(200, room)) else {
            panic!("a body that fits was held");
        };
        assert_eq!(line.get(), format!(r#"{{"body":{body},"status":200}}"#));
        assert!(room - line.get().len() < 2, "{}", line.get().len());
        let longer = dense(elements + 1);
        assert!(matches!(read(longer.clone(), room), Answer::Long(text) if text == longer));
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
            assert_eq!(body_of(&whole), sent);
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
        let cost = held.as_ref().map(|body| body.cost(4_096));
        assert_eq!(cost, Some(most + 2 + most * 6));
        assert!(Body::measured(vec![1; most + 1]).is_none());
        // Within what the service may send, and past the bound only as text.
        assert!(Body::measured(vec![0xff; MAX_ANSWER_BYTES / 2]).is_none());
    }
}
