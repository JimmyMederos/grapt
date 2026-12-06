//! Differential oracle: every failure path `decode_json` reports must equal the
//! path a path-tracking deserializer (`serde_path_to_error`) records for the
//! same target and input.
#![expect(
    dead_code,
    reason = "targets are decoded only to observe failure paths"
)]
use grapt_schema::{decode_json, deserialize_from_str, DecodeLimits, Optional, Required};
use grapt_types::SessionId;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_path_to_error::Segment;
use std::collections::BTreeMap;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    #[serde(deserialize_with = "deserialize_from_str")]
    session: SessionId,
    items: Vec<Item>,
    labels: BTreeMap<String, Vec<u8>>,
    mode: Mode,
    nested: Option<Nested>,
    required: Required<String>,
    trailing: Option<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    enabled: bool,
    #[serde(deserialize_with = "deserialize_from_str")]
    owner: SessionId,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Mode {
    Plain,
    Tagged { depth: u8 },
    Pair(u8, u8),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Nested {
    tuple: (u8, String),
    optional: Optional<String>,
    last: Vec<Vec<bool>>,
}

const VALID: &str = r#"{
  "session": "ses_ok",
  "items": [{"enabled": true, "owner": "ses_a"}, {"enabled": false, "owner": "ses_b"}],
  "labels": {"x": [1, 2]},
  "mode": {"tagged": {"depth": 3}},
  "nested": {"tuple": [1, "a"], "optional": "o", "last": [[true], [false, true]]},
  "required": "r",
  "trailing": 1
}"#;

/// Each case replaces exactly one fragment of the valid document.
const MUTATIONS: &[(&str, &str)] = &[
    (r#""session": "ses_ok""#, r#""session": "msg_wrong_kind""#),
    (r#""session": "ses_ok""#, r#""session": 7"#),
    (r#""owner": "ses_b""#, r#""owner": "nope""#),
    (r#""owner": "ses_a""#, r#""owner": "nope""#),
    (r#""enabled": false"#, r#""enabled": "no""#),
    (r#""enabled": true, "#, ""),
    (r#""enabled": true"#, r#""enabled": true, "extra": 1"#),
    (r#"[1, 2]"#, r#"[1, 300]"#),
    (r#"[1, 2]"#, r#"[1, "two"]"#),
    (r#"{"x": [1, 2]}"#, r#"{"x": [1, 2], "y": {}}"#),
    (r#"{"tagged": {"depth": 3}}"#, r#""unknown""#),
    (
        r#"{"tagged": {"depth": 3}}"#,
        r#"{"tagged": {"depth": -1}}"#,
    ),
    (r#"{"tagged": {"depth": 3}}"#, r#"{"pair": [1]}"#),
    (r#"{"tagged": {"depth": 3}}"#, r#"{"pair": [1, 2, 3]}"#),
    (r#"{"tagged": {"depth": 3}}"#, r#"{"elsewhere": {}}"#),
    (r#"[1, "a"]"#, r#"[1]"#),
    (r#"[1, "a"]"#, r#"[1, 2]"#),
    (r#""optional": "o""#, r#""optional": null"#),
    (r#"[false, true]"#, r#"[false, 1]"#),
    (r#"[[true], [false, true]]"#, r#"{}"#),
    (r#", "last": [[true], [false, true]]"#, ""),
    (r#""required": "r""#, r#""required": null"#),
    (r#""required": "r","#, ""),
    (r#""trailing": 1"#, r#""trailing": "1""#),
    (r#""trailing": 1"#, r#""trailing": 1, "after": true"#),
    (r#""items": ["#, r#""items": 5, "was": ["#),
];

fn limits() -> DecodeLimits {
    DecodeLimits::new(8_192, 16)
        .unwrap_or_else(|error| panic!("oracle limits: {error}"))
        .revealing_named_path_segments(64)
}

/// The path the tracking deserializer records, rendered in the decoder's syntax.
fn oracle<T: DeserializeOwned>(input: &str) -> Option<String> {
    let mut deserializer = serde_json::Deserializer::from_str(input);
    let error = serde_path_to_error::deserialize::<_, T>(&mut deserializer).err()?;
    let mut rendered = String::from("$");
    for segment in error.path().iter() {
        match segment {
            Segment::Seq { index } => rendered.push_str(&format!("[{index}]")),
            Segment::Map { key } => rendered.push_str(&format!(".{key}")),
            Segment::Enum { variant } => rendered.push_str(&format!(".{variant}")),
            Segment::Unknown => rendered.push_str(".?"),
        }
    }
    let message = error.inner().to_string();
    if let Some(field) = message
        .strip_prefix("missing field `")
        .and_then(|rest| rest.split('`').next())
    {
        rendered.push('.');
        rendered.push_str(field);
    }
    Some(rendered)
}

fn compare<T: DeserializeOwned + std::fmt::Debug>(input: &str) {
    let expected = oracle::<T>(input).unwrap_or_else(|| panic!("oracle accepted {input}"));
    match decode_json::<T>(input.as_bytes(), limits()) {
        Ok(value) => panic!("decoder accepted {input}: {value:?}"),
        Err(error) => assert_eq!(error.path(), expected, "input: {input}"),
    }
}

#[test]
fn the_valid_document_decodes() {
    let decoded = decode_json::<Document>(VALID.as_bytes(), limits());
    assert!(decoded.is_ok(), "{decoded:?}");
}

#[test]
fn every_mutation_reports_the_tracked_path() {
    for (from, to) in MUTATIONS {
        assert!(VALID.contains(from), "fragment {from} is in the document");
        compare::<Document>(&VALID.replacen(from, to, 1));
    }
}

#[test]
fn compact_and_reformatted_documents_agree() {
    // Positions are recovered from line and column, so newlines must not shift them.
    let compact: String = VALID.split('\n').map(str::trim).collect();
    for (from, to) in MUTATIONS {
        let from: String = from.replace(": ", ":").replace(", ", ",");
        let to: String = to.replace(": ", ":").replace(", ", ",");
        let input = compact.replace(": ", ":").replace(", ", ",");
        assert!(
            input.contains(&from),
            "fragment {from} is in the compact document"
        );
        compare::<Document>(&input.replacen(&from, &to, 1));
    }
}

#[test]
fn keys_with_escapes_and_brackets_inside_strings_do_not_confuse_the_scan() {
    compare::<BTreeMap<String, Vec<bool>>>(r#"{"a\"]}": [true], "kéy[0]": [true, 3]}"#);
    compare::<Vec<BTreeMap<String, u8>>>(r#"[{"}{": 1}, {"x": 1, "y": "z"}]"#);
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Event {
    Started { at: u8 },
    Stopped(Stop),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stop {
    code: u8,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Loose {
    Number(u8),
    Pair(u8, u8),
}

#[test]
fn malformed_array_elements_report_the_element_being_decoded() {
    for input in ["[1, x]", "[x]", "[1, {}]", "[1, [2]]", "[1,]", "[1, 2"] {
        compare::<Vec<u8>>(input);
    }
    compare::<Vec<Vec<u8>>>("[[1], [2, {}]]");
    compare::<BTreeMap<String, Vec<u8>>>(r#"{"a": [1, nul]}"#);
}

#[test]
fn values_serde_buffers_whole_are_attributed_to_the_value() {
    for input in [
        r#"[{"kind": "started", "at": 1}, {"kind": "started", "at": "x"}]"#,
        r#"[{"kind": "started", "at": 1}, {"kind": "bogus"}]"#,
        r#"[{"kind": "stopped", "code": 1, "extra": 2}]"#,
        r#"[{"at": 1}]"#,
    ] {
        compare::<Vec<Event>>(input);
    }
    compare::<BTreeMap<String, Event>>(r#"{"a": {"kind": "started", "at": 300}}"#);
    compare::<Vec<Loose>>(r#"[1, [1, 2], "x"]"#);
}

/// Shapes where the failure position cannot tell a buffered value from its
/// container. Pinned so the residue is explicit: the decoder names the
/// enclosing container (one step shorter or longer than a tracked path),
/// never a step outside the document's real structure.
#[test]
fn the_known_residue_is_pinned_to_the_enclosing_container() {
    let cases: &[(&str, &str, &str)] = &[
        // A buffered variant missing a field, as an array's last element: a
        // container whose last present member is nested and which misses a
        // field reports at the same position, and is far more common.
        (r#"[{"kind": "started"}]"#, "$.at", "$[0].at"),
    ];
    for (input, decoded, tracked) in cases {
        assert_eq!(
            oracle::<Vec<Event>>(input).as_deref(),
            Some(*tracked),
            "{input}"
        );
        let error = decode_json::<Vec<Event>>(input.as_bytes(), limits())
            .err()
            .unwrap_or_else(|| panic!("decoder accepted {input}"));
        assert_eq!(error.path(), *decoded, "{input}");
    }
}
