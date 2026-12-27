//! Canonical RFC 4648 base64 and base64url codecs shared across crates
//! without pulling an external crate into dependency-free owners.

const STANDARD_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL_SAFE_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

const URL_SAFE_REVERSE: [u8; 256] = {
    let mut table = [u8::MAX; 256];
    let mut index = 0;
    while index < URL_SAFE_ALPHABET.len() {
        table[URL_SAFE_ALPHABET[index] as usize] = index as u8;
        index += 1;
    }
    table
};

fn encode(bytes: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let triple = (u32::from(chunk[0]) << 16)
            | (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        out.push(alphabet[((triple >> 18) & 0x3F) as usize] as char);
        out.push(alphabet[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(alphabet[((triple >> 6) & 0x3F) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(alphabet[(triple & 0x3F) as usize] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

/// Encode bytes using the standard RFC 4648 alphabet with `=` padding.
pub fn encode_standard(bytes: &[u8]) -> String {
    encode(bytes, STANDARD_ALPHABET, true)
}

/// Encode bytes using the RFC 4648 URL-safe alphabet without padding.
pub fn encode_url_safe_no_pad(bytes: &[u8]) -> String {
    encode(bytes, URL_SAFE_ALPHABET, false)
}

fn standard_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Whether `bytes` is canonical padded standard-alphabet base64 (empty is valid).
pub fn is_valid_canonical_standard(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    if !bytes.len().is_multiple_of(4) {
        return false;
    }
    let padding = bytes.iter().rev().take_while(|byte| **byte == b'=').count();
    if padding > 2 {
        return false;
    }
    let content = bytes.len() - padding;
    if bytes[..content]
        .iter()
        .any(|byte| standard_value(*byte).is_none())
        || bytes[content..].iter().any(|byte| *byte != b'=')
    {
        return false;
    }
    match padding {
        0 => true,
        1 => standard_value(bytes[content - 1]).is_some_and(|value| value & 0b11 == 0),
        2 => standard_value(bytes[content - 1]).is_some_and(|value| value & 0b1111 == 0),
        _ => false,
    }
}

/// Decode canonical padded standard-alphabet base64, rejecting non-zero tail bits
/// and misplaced padding.
pub fn decode_standard_canonical(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    if !is_valid_canonical_standard(bytes) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let mut quantum = 0u32;
        let mut pad = 0u32;
        for &symbol in chunk {
            if symbol == b'=' {
                pad += 1;
                quantum <<= 6;
            } else {
                quantum = (quantum << 6) | u32::from(standard_value(symbol)?);
            }
        }
        for shift in (pad * 8..=16).rev().step_by(8) {
            out.push((quantum >> shift) as u8);
        }
    }
    Some(out)
}

/// Decode canonical unpadded URL-safe base64, rejecting non-zero trailing bits.
pub fn decode_url_safe_no_pad(text: &str) -> Option<Vec<u8>> {
    if text.len() % 4 == 1 {
        return None;
    }
    let mut value: u32 = 0;
    let mut bits = 0usize;
    let mut out = Vec::new();
    for byte in text.bytes() {
        let index = URL_SAFE_REVERSE[usize::from(byte)];
        if index == u8::MAX {
            return None;
        }
        value = (value << 6) | u32::from(index);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((value >> bits) as u8);
            // Keep only unemitted bits so `value` cannot overflow `u32`.
            value &= (1u32 << bits) - 1;
        }
    }
    if bits > 0 && value & ((1 << bits) - 1) != 0 {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_separates_standard_from_url_safe_alphabets() {
        let sample = [0xfb, 0xff, 0xfe, 0x00, 0x10];
        let std_encoded = encode_standard(&sample);
        let url_encoded = encode_url_safe_no_pad(&sample);
        assert_eq!(std_encoded, "+//+ABA=");
        assert_eq!(url_encoded, "-__-ABA");
        assert_eq!(
            decode_standard_canonical(&std_encoded),
            Some(sample.to_vec())
        );
        assert_eq!(decode_url_safe_no_pad(&url_encoded), Some(sample.to_vec()));
        assert_eq!(decode_standard_canonical("-__-"), None);
        assert_eq!(decode_url_safe_no_pad("+//+"), None);
        assert_eq!(decode_standard_canonical(&url_encoded), None);
        assert_eq!(decode_url_safe_no_pad(&std_encoded), None);
        assert_eq!(decode_standard_canonical(""), Some(Vec::new()));
        assert_eq!(decode_url_safe_no_pad(""), Some(Vec::new()));
    }

    #[test]
    fn rejects_invalid_lengths_padding_whitespace_and_nonzero_tail_bits() {
        for bad_url in ["A", "YWJjA", "AB", "AAB", "AA==", "AA=A", "AA AA", "AA\n"] {
            assert_eq!(decode_url_safe_no_pad(bad_url), None, "url: {bad_url:?}");
        }
        for bad_std in [
            "A", "AB==", "AAB=", "AA=A", "A==A", "====", "AA AA", "AAA\n",
        ] {
            assert_eq!(decode_standard_canonical(bad_std), None, "std: {bad_std:?}");
            assert!(!is_valid_canonical_standard(bad_std.as_bytes()));
        }
    }
}
