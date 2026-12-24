//! What a form may carry, decided before it is stored by the bounds every
//! reader decodes it with. A form past them would commit and then end its
//! Session's streams, lists and snapshots until somebody settled it unseen.
use grapt_types::form::{
    MAX_FORM_FIELDS, MAX_FORM_KEY_BYTES, MAX_FORM_VALUE_BYTES, MAX_FORM_VALUE_DEPTH,
    MAX_FORM_VALUE_ITEMS, MAX_FORM_VALUE_KEYS, MAX_FORM_VALUE_NODES,
};
use serde_json::Value;

/// Why no reader could decode a form of these `fields` and `metadata`, if so.
pub(super) fn refusal(fields: &Value, metadata: Option<&Value>) -> Option<&'static str> {
    let rows = fields.as_array().map(Vec::as_slice).unwrap_or_default();
    if rows.is_empty() || rows.len() > MAX_FORM_FIELDS {
        return Some("a form has between 1 and 256 fields");
    }
    if let Some(reason) = rows.iter().find_map(|field| Measure::of(field).err()) {
        return Some(reason);
    }
    metadata.and_then(|metadata| Measure::of(metadata).err())
}

/// What one field or the metadata holds, counted as its decoder counts it.
#[derive(Default)]
struct Measure {
    nodes: usize,
    keys: usize,
    items: usize,
    encoded: usize,
}

impl Measure {
    fn of(value: &Value) -> Result<(), &'static str> {
        if !value.is_object() {
            return Err("its metadata and each field must be an object");
        }
        Self::default().add(value, 1)
    }

    fn add(&mut self, value: &Value, depth: usize) -> Result<(), &'static str> {
        self.nodes += 1;
        self.encoded += match value {
            Value::Null | Value::Bool(true) => 4,
            Value::Bool(false) => 5,
            // A float is counted in plain notation, longer than it is stored.
            Value::Number(number) => match number.as_f64().filter(|_| number.is_f64()) {
                Some(float) => float.to_string().len(),
                None => number.to_string().len(),
            },
            Value::String(text) => encoded_bytes(text),
            Value::Array(_) | Value::Object(_) => 2,
        };
        match value {
            Value::Array(items) => {
                self.items += items.len();
                self.encoded += items.len().saturating_sub(1);
            }
            Value::Object(entries) => {
                self.keys += entries.len();
                self.encoded += (2 * entries.len()).saturating_sub(1);
                self.encoded += entries.keys().map(|key| encoded_bytes(key)).sum::<usize>();
                if entries.keys().any(|key| key.len() > MAX_FORM_KEY_BYTES) {
                    return Err("a key in it is longer than 256 bytes");
                }
            }
            _ => {}
        }
        if self.encoded > MAX_FORM_VALUE_BYTES {
            return Err("its metadata and each field may hold 64 KiB");
        }
        if depth > MAX_FORM_VALUE_DEPTH
            || self.nodes > MAX_FORM_VALUE_NODES
            || self.keys > MAX_FORM_VALUE_KEYS
            || self.items > MAX_FORM_VALUE_ITEMS
        {
            return Err("its metadata or a field nests too many values");
        }
        match value {
            Value::Array(items) => items.iter().try_for_each(|item| self.add(item, depth + 1)),
            Value::Object(entries) => entries
                .values()
                .try_for_each(|entry| self.add(entry, depth + 1)),
            _ => Ok(()),
        }
    }
}

/// The bytes of `text` as a JSON string.
fn encoded_bytes(text: &str) -> usize {
    let escaped = text.bytes().map(|byte| match byte {
        b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
        0..=0x1f => 6,
        _ => 1,
    });
    2 + escaped.sum::<usize>()
}
