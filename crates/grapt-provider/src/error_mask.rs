//! Mask and bound local excerpts before provider text leaves its diagnostic boundary.
use std::fmt;

mod secret_shapes;

pub(crate) const MAX_ERROR_BYTES: usize = 16 * 1024;
pub const ERROR_TEXT_BYTES: usize = 512;
pub(super) const MASK: &str = "[redacted]";
pub(super) const TRUNCATED: &str = crate::fragment::BoundedDetail::TRUNCATION_MARKER;

/// Already masked and bounded. Debug never renders provider-authored text.
pub struct MaskedErrorText(String);
impl fmt::Debug for MaskedErrorText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MaskedErrorText([local diagnostic])")
    }
}
impl MaskedErrorText {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Input is the classifier's hard-bounded prefix, not an independent body read.
/// Mask on **decoded** content and serialize only afterwards: masking
/// serialized bytes hides a value behind its JSON escape (an escaped home, a
/// query inside a message) because the finders read plain text. A JSON body is
/// therefore walked as values, each string masked, then serialized once; a
/// plain body is masked in place. Classification keeps its original bytes.
pub(crate) fn mask(bytes: &[u8], secret: &str) -> MaskedErrorText {
    let bytes = &bytes[..bytes.len().min(MAX_ERROR_BYTES)];
    let prefix: String = secret.chars().take(MAX_ERROR_BYTES).collect();
    let escaped = serde_json::to_string(&prefix).unwrap_or_default();
    let inner = escaped
        .get(1..escaped.len().saturating_sub(1))
        .unwrap_or_default();
    let mut text = match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(mut value) => {
            mask_json(&mut value, secret, inner);
            serde_json::to_string(&value)
                .unwrap_or_else(|_| "[provider error text could not be decoded]".to_owned())
        }
        // Malformed escaped content cannot be decoded safely.
        Err(_) if bytes.contains(&b'\\') => {
            return MaskedErrorText(
                "[provider error text withheld: malformed escaped content]".into(),
            )
        }
        Err(_) => {
            // Remove a truncated raw key before lossy UTF-8 decoding, so a cap
            // inside a multibyte key cannot turn the private prefix into
            // unmatched text.
            let cut = [secret, inner]
                .iter()
                .filter(|pattern| !pattern.is_empty())
                .filter_map(|pattern| {
                    (0..bytes.len()).find(|at| pattern.as_bytes().starts_with(&bytes[*at..]))
                })
                .min()
                .unwrap_or(bytes.len());
            let mut text = String::from_utf8_lossy(&bytes[..cut]).into_owned();
            if cut < bytes.len() {
                text.push_str(MASK);
            }
            mask_text(&mut text, secret, inner);
            text
        }
    };
    if text.len() > ERROR_TEXT_BYTES {
        let mut cut = ERROR_TEXT_BYTES - TRUNCATED.len();
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str(TRUNCATED);
    }
    MaskedErrorText(text)
}

/// Mask every string in a parsed body, keys included; the excerpt is a
/// diagnostic, not a contract. A key naming a credential redacts its whole
/// value: walked as values, the key is the only place that relation is readable.
fn mask_json(value: &mut serde_json::Value, secret: &str, inner: &str) {
    match value {
        serde_json::Value::String(text) => mask_text(text, secret, inner),
        serde_json::Value::Array(items) => {
            for item in items {
                mask_json(item, secret, inner);
            }
        }
        serde_json::Value::Object(entries) => {
            let mut rebuilt = serde_json::Map::with_capacity(entries.len());
            for (mut key, mut item) in std::mem::take(entries) {
                mask_text(&mut key, secret, inner);
                if secret_shapes::sensitive(&key) {
                    if !item.is_null() {
                        item = serde_json::Value::String(MASK.to_owned());
                    }
                } else {
                    mask_json(&mut item, secret, inner);
                }
                // Two masked keys can collide; keep both facts.
                if rebuilt.contains_key(&key) {
                    key.push_str(MASK);
                }
                rebuilt.insert(key, item);
            }
            *entries = rebuilt;
        }
        _ => (),
    }
}

/// Replace every known secret and every recognised shape in one decoded string.
fn mask_text(text: &mut String, secret: &str, inner: &str) {
    let mut ranges = Vec::new();
    mark_known(text, secret, &mut ranges);
    if !inner.is_empty() && inner != secret {
        mark_known(text, inner, &mut ranges);
    }
    secret_shapes::mark(text, &mut ranges);
    ranges.sort_unstable();
    let mut output = String::with_capacity(text.len());
    let mut at = 0;
    for (start, end) in ranges {
        if end <= at {
            continue;
        }
        if start > at {
            output.push_str(&text[at..start]);
        }
        if start >= at {
            output.push_str(MASK);
        }
        at = end;
    }
    output.push_str(&text[at..]);
    *text = output;
}
fn mark_known(text: &str, secret: &str, ranges: &mut Vec<(usize, usize)>) {
    if secret.is_empty() {
        return;
    }
    ranges.extend(
        text.match_indices(secret)
            .map(|(at, _)| (at, at + secret.len())),
    );
    // A read cap can leave any proper prefix of the current key at the end.
    for (at, _) in text.char_indices() {
        if secret.starts_with(&text[at..]) {
            ranges.push((at, text.len()));
            break;
        }
    }
}
