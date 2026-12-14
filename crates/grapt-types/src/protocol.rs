//! Protocol compatibility identity. Law (foundational report row
//! `protocol`/`tool`): "generated DTO/tool schemas are checked projections,
//! never hand-maintained competing truth." A [`ProtocolVersion`] is the explicit
//! compatibility identity a generated protocol/DTO layer is checked against — it
//! is never inferred from the shape of a payload.
//!
//! The protocol's text bounds live here too: the DTO string and prompt text
//! byte ceilings, and the UTF-16 measure a bounded recent value is charged
//! by, shared by the HTTP surface and the engine that produces its text.

/// Codex wire compatibility version for ChatGPT model discovery and inference.
/// Tracks OpenAI Codex CLI 0.177.3, independently of Grapt's package version:
/// the backend filters models by `minimal_client_version`.
pub const CODEX_COMPATIBILITY_VERSION: &str = "0.177.3";

crate::id::opaque_id! {
    /// An explicit protocol compatibility identity. Two peers agree only when
    /// their versions match exactly; compatibility is never guessed from a
    /// payload's fields.
    ProtocolVersion
}

/// The largest UTF-8 byte length one DTO string may carry.
pub const MAX_DTO_STRING_BYTES: usize = 262_144;
/// The largest UTF-8 byte length one prompt text may carry.
pub const MAX_PROMPT_TEXT_BYTES: usize = 65_536;

/// The UTF-8 byte length of the decoded UTF-16 text. A surrogate pair is
/// four bytes, and so is a lone surrogate, which has no UTF-8 form: the
/// measure stays fail-closed for a value cut inside a pair.
pub fn utf16_encoded_len(units: &[u16]) -> usize {
    let mut total: usize = 0;
    let mut index = 0;
    while let Some(&unit) = units.get(index) {
        let paired = (0xD800..=0xDBFF).contains(&unit)
            && units
                .get(index + 1)
                .is_some_and(|next| (0xDC00..=0xDFFF).contains(next));
        let (bytes, width) = if paired {
            (4, 2)
        } else if (0xD800..=0xDFFF).contains(&unit) {
            (4, 1)
        } else {
            (char::from_u32(u32::from(unit)).map_or(4, char::len_utf8), 1)
        };
        total = total.saturating_add(bytes);
        index += width;
    }
    total
}

/// Whether the UTF-16 text fits one DTO string by [`utf16_encoded_len`].
pub fn utf16_fits_dto_string(units: &[u16]) -> bool {
    utf16_encoded_len(units) <= MAX_DTO_STRING_BYTES
}

#[cfg(test)]
mod tests {
    use super::{utf16_encoded_len, utf16_fits_dto_string, ProtocolVersion, MAX_DTO_STRING_BYTES};

    #[test]
    fn protocol_version_is_an_explicit_non_empty_identity() {
        assert!(ProtocolVersion::new("2026-08-08").is_some());
        assert!(ProtocolVersion::new("").is_none());
    }

    #[test]
    fn surrogates_are_charged_four_bytes_whether_paired_or_lone() {
        let pair: Vec<u16> = "\u{1F600}".encode_utf16().collect();
        assert_eq!(utf16_encoded_len(&pair), 4);
        assert_eq!(utf16_encoded_len(&pair[..1]), 4);
        assert_eq!(utf16_encoded_len(&pair[1..]), 4);
        assert_eq!(utf16_encoded_len(&[0x41, 0x00E9, 0x20AC]), 1 + 2 + 3);
    }

    #[test]
    fn the_dto_bound_admits_its_ceiling_and_refuses_one_past() {
        let ceiling = vec![0x41; MAX_DTO_STRING_BYTES];
        assert!(utf16_fits_dto_string(&ceiling));
        let past = vec![0x41; MAX_DTO_STRING_BYTES + 1];
        assert!(!utf16_fits_dto_string(&past));
    }
}
