//! Repair of tool input that is not quite JSON but has only one reading.

use grapt_runtime::BoundedToolInput;
use serde::de::IgnoredAny;

/// `input` as valid JSON when all that is wrong with it is a comma before a
/// closing bracket or a raw control character inside a string. Input that
/// stops early is never completed: the rest of the call may be missing.
pub fn well_formed(input: &BoundedToolInput) -> Option<BoundedToolInput> {
    let bytes = input.as_bytes();
    if serde_json::from_slice::<IgnoredAny>(bytes).is_ok() {
        return None;
    }
    let mut repaired = Vec::with_capacity(bytes.len());
    let mut in_string = false;
    let mut escaped = false;
    for (at, &byte) in bytes.iter().enumerate() {
        if in_string {
            if byte < 0x20 && !escaped {
                repaired.extend_from_slice(format!("\\u{byte:04x}").as_bytes());
                continue;
            }
            (in_string, escaped) = (escaped || byte != b'"', !escaped && byte == b'\\');
        } else if byte == b'"' {
            in_string = true;
        } else if byte == b',' && closes_next(&bytes[at + 1..]) {
            continue;
        }
        repaired.push(byte);
    }
    serde_json::from_slice::<IgnoredAny>(&repaired).ok()?;
    BoundedToolInput::new(repaired).ok()
}

fn closes_next(rest: &[u8]) -> bool {
    let next = rest.iter().find(|byte| !byte.is_ascii_whitespace());
    matches!(next, Some(b'}' | b']'))
}
