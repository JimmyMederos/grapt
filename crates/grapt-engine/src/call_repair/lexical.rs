//! Repairs that need the original JSON tokens, and recovery of wire history.

use std::collections::BTreeMap;
use std::path::Path;

use grapt_runtime::BoundedToolInput;
use grapt_types::tool_lens::{arguments, LensPin};
use serde::de::IgnoredAny;
use serde_json::{value::RawValue, Map, Value};

use super::{Kind, Repair, ToolSchemas, ALIASES};
use crate::tool_json::{repeats_key, unique_value};
use crate::tool_lens::LensVocabulary;

/// `input` as valid JSON when all that is wrong with it is a comma before a
/// closing bracket or a raw control character inside a string. Input that
/// stops early is never completed: the rest of the call may be missing.
pub(super) fn well_formed(bytes: &[u8]) -> Option<BoundedToolInput> {
    if bytes.len() > grapt_runtime::TOOL_INPUT_MAX_BYTES
        || serde_json::from_slice::<IgnoredAny>(bytes).is_ok()
    {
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
            if matches!(
                repaired.iter().rev().find(|b| !b.is_ascii_whitespace()),
                Some(b'{' | b'[')
            ) {
                return None;
            }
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

/// Retain raw history but provide valid JSON for every wire route. Only
/// syntax is recovered, never canonical names or decoded coordinates.
pub(crate) fn replay_arguments(
    raw: &grapt_provider::CodexToolText,
) -> grapt_provider::CodexToolText {
    let Some(fixed) = well_formed(raw.as_str().as_bytes()) else {
        return raw.clone();
    };
    if repeats_key(fixed.as_bytes()) {
        return raw.clone();
    }
    match std::str::from_utf8(fixed.as_bytes()) {
        Ok(object) => raw.clone().with_recovered_object(object.to_owned()),
        Err(_) => raw.clone(),
    }
}

impl ToolSchemas {
    /// Only direct builtin calls pass through here. Keep wire names until the
    /// lens has interpreted them, including Google's inclusive EndLine.
    pub fn repair_wire(
        &self,
        tool: &str,
        input: BoundedToolInput,
        vocabulary: &LensVocabulary,
    ) -> (BoundedToolInput, Option<Repair>) {
        let Some(fields) = self.builtin(tool) else {
            return (input, None);
        };
        let (input, syntax) = match well_formed(input.as_bytes()) {
            Some(fixed) => (fixed, Some(Repair::Syntax)),
            None => (input, None),
        };
        let integer = |key: &str| {
            let name = vocabulary.canonical_param_for(tool, key);
            let declared = alias(tool, name).unwrap_or(name);
            fields.kinds.get(declared) == Some(&Kind::Integer)
        };
        match whole_decimals(&input, integer) {
            Some(fixed) => (fixed, Some(Repair::Coercion)),
            None => (input, syntax),
        }
    }
}

fn alias(tool: &str, key: &str) -> Option<&'static str> {
    ALIASES
        .iter()
        .find(|r| r.applies_to(tool) && r.alias == key)
        .map(|r| r.declared)
}

/// Keep the source tokens until after alias resolution. Parsing the object
/// as a Value would lose whitespace, key order and numeric spellings.
pub(super) fn repair_write(
    bytes: &[u8],
    fields: &super::Fields,
) -> Option<(BoundedToolInput, Repair)> {
    let mut object: BTreeMap<String, &RawValue> = unique_value(bytes)?;
    let mut renamed = false;
    for rule in fields.aliases("write") {
        if let Some(value) = object.remove(rule.alias) {
            if object.insert(rule.declared.to_owned(), value).is_some() {
                return None;
            }
            renamed = true;
        }
    }
    let encoded;
    let repair = match object.get("content").map(|v| v.get()) {
        Some(text)
            if text.starts_with('{')
                && object.get("path").is_some_and(|path| json_target(path)) =>
        {
            encoded = serde_json::value::to_raw_value(text).ok()?;
            object.insert("content".to_owned(), &encoded);
            if renamed {
                Repair::AliasAndCoercion
            } else {
                Repair::Coercion
            }
        }
        _ if renamed => Repair::Alias,
        _ => return None,
    };
    let input = BoundedToolInput::new(serde_json::to_vec(&object).ok()?).ok()?;
    Some((input, repair))
}

fn json_target(raw: &RawValue) -> bool {
    let Ok(path) = serde_json::from_str::<String>(raw.get()) else {
        return false;
    };
    // Path::extension alone skips trailing separators and "/.".
    path.rsplit(['/', '\\'])
        .next()
        .and_then(|name| Path::new(name).extension())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

/// Inspect the original tokens. Even a fractional number can round to 2.0
/// when read as f64. Never serialize a map that would drop a repeated key.
fn whole_decimals(
    input: &BoundedToolInput,
    integer: impl Fn(&str) -> bool,
) -> Option<BoundedToolInput> {
    let bytes = input.as_bytes();
    if !bytes.windows(2).any(|pair| pair == b".0") || repeats_key(bytes) {
        return None;
    }
    let mut object: BTreeMap<String, &RawValue> = serde_json::from_slice(bytes).ok()?;
    let mut changed = false;
    for (key, value) in &mut object {
        let Some((digits, fraction)) = value.get().split_once('.') else {
            continue;
        };
        if integer(key)
            && fraction.bytes().all(|b| b == b'0')
            && digits.parse::<u64>().is_ok_and(|n| n <= 1 << 53)
        {
            *value = serde_json::from_str(digits).ok()?;
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    BoundedToolInput::new(serde_json::to_vec(&object).ok()?).ok()
}

/// Recover the same read window from immutable wire history. A supplied
/// coordinate we cannot recover must never masquerade as an omitted one.
pub(crate) fn recorded_arguments(
    pin: Option<LensPin>,
    tool: &str,
    text: &str,
) -> Option<Map<String, Value>> {
    let tool = arguments::recorded_tool(tool);
    let input = BoundedToolInput::new(text.as_bytes().to_vec()).ok()?;
    let input = well_formed(input.as_bytes()).unwrap_or(input);
    let coordinates: &[&str] = match tool {
        "read" => &["offset", "limit"],
        "read_lines" => &["start_line", "start_column", "line_count"],
        _ => &[],
    };
    let integer = |key: &str| {
        coordinates.contains(&alias(tool, key).unwrap_or(key))
            || (tool == "read" && matches!(key, "StartLine" | "EndLine" | "endLine" | "end_line"))
    };
    let input = if coordinates.is_empty() {
        input
    } else {
        whole_decimals(&input, integer).unwrap_or(input)
    };
    let Value::Object(fields) = unique_value(input.as_bytes())? else {
        return None;
    };
    let mut fields = arguments::recorded_arguments(pin, tool, fields, Value::as_u64)?;
    if coordinates.is_empty() {
        return Some(fields);
    }
    if tool == "read_lines" {
        if let Some(value) = fields.get_mut("structured") {
            match value {
                Value::Bool(_) | Value::Null => {}
                Value::String(s) if s == "true" => *value = Value::Bool(true),
                Value::String(s) if s == "false" => *value = Value::Bool(false),
                _ => return None,
            }
        }
    }
    for rule in ALIASES
        .iter()
        .filter(|r| r.applies_to(tool) && coordinates.contains(&r.declared))
    {
        if let Some(value) = fields.remove(rule.alias) {
            if fields.insert(rule.declared.into(), value).is_some() {
                return None;
            }
        }
    }
    for key in coordinates {
        if let Some(value) = fields.get_mut(*key) {
            if let Some(digits) = value.as_str() {
                *value = Value::from(digits.parse::<u64>().ok()?);
            }
            if !value.is_null() {
                value.as_u64()?;
            }
        }
    }
    Some(fields)
}
