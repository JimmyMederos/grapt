//! AWS Signature Version 4 header signing.
//!
//! Canonicalization follows the published SigV4 rules for non-S3 services:
//! the path is normalized and percent-encoded a second time, query pairs are
//! decoded, re-encoded and sorted, header values are space-collapsed, and the
//! payload is always hashed. `authorization`, `user-agent`, `x-amzn-trace-id`
//! and `transfer-encoding` are never signed because intermediaries may rewrite
//! them.
use ring::{digest, hmac};
use std::collections::BTreeMap;
use std::fmt::Write as _;

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const UNSIGNED_HEADERS: [&str; 4] = [
    "authorization",
    "user-agent",
    "x-amzn-trace-id",
    "transfer-encoding",
];

/// One resolved credential set. Borrowed so callers keep custody of secrets.
#[derive(Clone, Copy)]
pub(crate) struct Key<'a> {
    pub(crate) access_key_id: &'a str,
    pub(crate) secret_access_key: &'a str,
    pub(crate) session_token: Option<&'a str>,
}

impl std::fmt::Debug for Key<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Key").finish_non_exhaustive()
    }
}

/// The credential scope: where and when the signature is valid.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub(crate) region: &'a str,
    pub(crate) service: &'a str,
    /// Whole seconds since the Unix epoch.
    pub(crate) unix_seconds: i64,
}

/// The request parts SigV4 covers.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Message<'a> {
    pub(crate) method: &'a str,
    /// `host` or `host:port`; used only when `headers` carries no `host`.
    pub(crate) authority: &'a str,
    /// The request path exactly as it appears on the wire.
    pub(crate) path: &'a str,
    pub(crate) query: Option<&'a str>,
    pub(crate) headers: &'a [(&'a str, &'a str)],
    pub(crate) body: &'a [u8],
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Options {
    /// Resolve `.`/`..` and empty segments before encoding. Every non-S3 service.
    pub(crate) normalize_path: bool,
    /// Also send and sign `x-amz-content-sha256`.
    pub(crate) content_sha256_header: bool,
}

/// The canonical request and what it committed to.
#[derive(Debug)]
pub(crate) struct Canonical {
    pub(crate) request: String,
    signed_headers: String,
    amz_date: String,
    /// Headers the signature covers that the caller must add, before `authorization`.
    added: Vec<(&'static str, String)>,
}

impl Canonical {
    fn date(&self) -> &str {
        self.amz_date.get(..8).unwrap_or_default()
    }

    fn credential_scope(&self, scope: Scope<'_>) -> String {
        format!(
            "{}/{}/{}/aws4_request",
            self.date(),
            scope.region,
            scope.service
        )
    }
}

/// Sign `message`, returning the headers to set on it, `authorization` last.
pub(crate) fn sign(
    key: Key<'_>,
    scope: Scope<'_>,
    message: Message<'_>,
    options: Options,
) -> Vec<(&'static str, String)> {
    let canonical = canonical(key, scope, message, options);
    let string_to_sign = string_to_sign(&canonical, scope);
    let signature = signature(key, &canonical, scope, &string_to_sign);
    let authorization = format!(
        "{ALGORITHM} Credential={}/{}, SignedHeaders={}, Signature={signature}",
        key.access_key_id,
        canonical.credential_scope(scope),
        canonical.signed_headers
    );
    let mut headers = canonical.added;
    headers.push(("authorization", authorization));
    headers
}

pub(crate) fn canonical(
    key: Key<'_>,
    scope: Scope<'_>,
    message: Message<'_>,
    options: Options,
) -> Canonical {
    let amz_date = super::time::amz_date(scope.unix_seconds);
    let payload_hash = sha256_hex(message.body);

    let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in message.headers {
        headers
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push(trim_all(value));
    }
    headers
        .entry("host".to_owned())
        .or_insert_with(|| vec![message.authority.to_owned()]);
    let mut added = vec![("x-amz-date", amz_date.clone())];
    if let Some(token) = key.session_token {
        added.push(("x-amz-security-token", token.to_owned()));
    }
    if options.content_sha256_header {
        added.push(("x-amz-content-sha256", payload_hash.clone()));
    }
    for (name, value) in &added {
        headers.insert((*name).to_owned(), vec![value.clone()]);
    }

    let mut request = String::new();
    request.push_str(message.method);
    request.push('\n');
    let path = if options.normalize_path {
        normalize_path(message.path)
    } else {
        message.path.to_owned()
    };
    request.push_str(&encode(&path, true));
    request.push('\n');
    request.push_str(&canonical_query(message.query.unwrap_or_default()));
    request.push('\n');
    let mut signed_headers = String::new();
    for (name, values) in &headers {
        if UNSIGNED_HEADERS.contains(&name.as_str()) {
            continue;
        }
        let _ = writeln!(request, "{name}:{}", values.join(","));
        if !signed_headers.is_empty() {
            signed_headers.push(';');
        }
        signed_headers.push_str(name);
    }
    request.push('\n');
    request.push_str(&signed_headers);
    request.push('\n');
    request.push_str(&payload_hash);
    Canonical {
        request,
        signed_headers,
        amz_date,
        added,
    }
}

pub(crate) fn string_to_sign(canonical: &Canonical, scope: Scope<'_>) -> String {
    format!(
        "{ALGORITHM}\n{}\n{}\n{}",
        canonical.amz_date,
        canonical.credential_scope(scope),
        sha256_hex(canonical.request.as_bytes())
    )
}

/// Hex HMAC of `string_to_sign` under the key derived for this date and scope.
pub(crate) fn signature(
    key: Key<'_>,
    canonical: &Canonical,
    scope: Scope<'_>,
    string_to_sign: &str,
) -> String {
    let mut signing_key = format!("AWS4{}", key.secret_access_key).into_bytes();
    for part in [
        canonical.date(),
        scope.region,
        scope.service,
        "aws4_request",
    ] {
        let next = hmac_sha256(&signing_key, part.as_bytes());
        signing_key.fill(0);
        signing_key = next;
    }
    let signature = hex(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    signing_key.fill(0);
    signature
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data)
        .as_ref()
        .to_vec()
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, data).as_ref())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Trim surrounding spaces and collapse every run of spaces to one.
fn trim_all(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut previous_space = false;
    for character in value.trim_matches(' ').chars() {
        if character == ' ' && previous_space {
            continue;
        }
        previous_space = character == ' ';
        out.push(character);
    }
    out
}

fn normalize_path(path: &str) -> String {
    if path.is_empty() {
        return "/".to_owned();
    }
    let rooted = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    if !rooted.contains('.') && !rooted.contains("//") {
        return rooted;
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in rooted.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut normalized = format!("/{}", segments.join("/"));
    let trailing = ["/", "/.", "/./", "/..", "/../"]
        .iter()
        .any(|suffix| rooted.ends_with(suffix));
    if trailing && !normalized.ends_with('/') {
        normalized.push('/');
    }
    normalized
}

/// Percent-encode every byte outside the unreserved set (and `/` when `keep_slash`).
pub(crate) fn encode(value: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (keep_slash && byte == b'/')
        {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn canonical_query(query: &str) -> String {
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (
                encode(&form_decode(name), false),
                encode(&form_decode(value), false),
            )
        })
        .collect();
    pairs.sort();
    let mut out = String::new();
    for (name, value) in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(&name);
        out.push('=');
        out.push_str(&value);
    }
    out
}

/// `application/x-www-form-urlencoded` decoding: `+` is a space, `%XX` a byte.
fn form_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        let escaped = (byte == b'%')
            .then(|| bytes.get(index + 1..index + 3))
            .flatten()
            .filter(|pair| pair.iter().all(u8::is_ascii_hexdigit))
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (byte, escaped) {
            (_, Some(decoded)) => {
                out.push(decoded);
                index += 3;
            }
            (b'+', None) => {
                out.push(b' ');
                index += 1;
            }
            (other, None) => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
#[path = "sigv4_tests.rs"]
mod tests;
