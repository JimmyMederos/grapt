//! Bound the text projected to the public API.

/// Public wire string ceiling. This is deliberately separate from the durable
/// capture bound: the public projection may compact, but never narrow truth.
pub(super) const PUBLIC_CONTENT_BYTES: usize = 256 * 1_024;

pub(crate) fn public_content(value: &str) -> &str {
    let mut end = value.len().min(PUBLIC_CONTENT_BYTES);
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}
