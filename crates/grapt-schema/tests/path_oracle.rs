//! Public decode paths for values buffered by Serde's enum visitors.
#![expect(
    dead_code,
    reason = "targets are decoded only to observe failure paths"
)]
use grapt_schema::{decode_json, DecodeLimits};
use serde::{de::DeserializeOwned, Deserialize};
use std::fmt::Debug;

#[track_caller]
fn assert_path<T: DeserializeOwned + Debug>(input: &[u8], expected: &str) {
    let limits = DecodeLimits::new(8_192, 16)
        .unwrap_or_else(|error| panic!("test limits: {error}"))
        .revealing_named_path_segments(64);
    match decode_json::<T>(input, limits) {
        Ok(value) => panic!("decoder accepted {value:?}"),
        Err(error) => assert_eq!(error.path(), expected),
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind")]
enum Event {
    Start { count: u8 },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Loose {
    Number(u8),
    Pair(u8, u8),
}

#[derive(Debug, Deserialize)]
struct WrappedLoose {
    value: Loose,
    tail: u8,
}

#[test]
fn untagged_object_failure_points_to_the_wrapped_value() {
    assert_path::<WrappedLoose>(br#"{"value":{"n":1},"tail":1}"#, "$.value");
}

#[test]
fn untagged_object_failure_points_to_the_current_sequence_element() {
    assert_path::<Vec<Loose>>(br#"[{"n":1},1]"#, "$[0]");
}

#[test]
fn a_missing_buffered_variant_field_includes_the_sequence_index() {
    assert_path::<Vec<Event>>(br#"[{"kind":"Start"}]"#, "$[0].count");
}
