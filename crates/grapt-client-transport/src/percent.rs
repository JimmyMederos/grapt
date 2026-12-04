//! Percent-encoding of what a request carries as text: query values, and the
//! names a route places in one path segment.

/// Escape everything outside the unreserved set of RFC 3986.
///
/// That is wider than strictly necessary, and deliberately so: a cursor is an
/// opaque server token, a location is a Windows path with backslashes, colons
/// and spaces in it, and a server name may hold a `/`. Encoding only what
/// "looks dangerous" is how a `&` in a directory name becomes a second query
/// parameter, or a `/` in a name a second path segment.
pub(crate) fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(*byte))
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}
