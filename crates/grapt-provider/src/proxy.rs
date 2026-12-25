//! Explicit, user-owned outbound HTTPS proxy configuration for `grapt-provider`.
//!
//! `grapt-provider` disables ambient proxy discovery (`no_proxy`, no
//! `system-proxy` feature) so untrusted environment variables and repository
//! configuration cannot silently redirect provider model traffic. Only a
//! validated [`HttpsProxy`] explicitly attached by the caller routes outbound
//! provider HTTPS requests through an HTTP `CONNECT` tunnel; plaintext loopback
//! endpoints and loopback HTTPS targets never leave the host through the proxy.

use std::fmt;

/// Maximum UTF-8 bytes accepted for an explicit proxy URL.
pub const MAX_HTTPS_PROXY_BYTES: usize = 2_048;

/// Loopback targets that must never be routed through an external proxy.
const LOOPBACK_NO_PROXY: &str =
    "localhost,.localhost,localhost.,.localhost.,127.0.0.0/8,::1,::ffff:127.0.0.0/104,0.0.0.0,::";

/// Why an explicit HTTPS proxy URL was rejected.
///
/// No variant carries the raw input string, so embedded proxy credentials can
/// never leak through `Display`, `Debug`, logs, or user-facing refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HttpsProxyError {
    #[error("must not be empty")]
    Empty,
    #[error("exceeds the {max_bytes}-byte limit")]
    TooLong { max_bytes: usize },
    #[error("must not contain whitespace or control characters")]
    ControlOrWhitespace,
    #[error("must be a valid http:// or https:// proxy URL")]
    InvalidUrl,
    #[error("must use http:// or https://")]
    UnsupportedScheme,
    #[error("must include a host")]
    MissingHost,
    #[error("has an invalid proxy host")]
    InvalidHost,
    #[error("must not use port 0")]
    InvalidPort,
    #[error("must not include a path, query, or fragment")]
    UnexpectedPathOrQuery,
    #[error("has malformed proxy credentials")]
    MalformedCredentials,
}

/// A validated explicit proxy URL for outbound HTTPS provider requests.
///
/// Both [`fmt::Debug`] and [`fmt::Display`] redact embedded userinfo so proxy
/// credentials cannot leak into logs, diagnostics, or error chains.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpsProxy {
    url: reqwest::Url,
    redacted: String,
    authenticated: bool,
}

impl HttpsProxy {
    /// Parse and validate an explicit `http://` or `https://` proxy URL.
    pub fn parse(raw: &str) -> Result<Self, HttpsProxyError> {
        if raw.is_empty() {
            return Err(HttpsProxyError::Empty);
        }
        if raw.len() > MAX_HTTPS_PROXY_BYTES {
            return Err(HttpsProxyError::TooLong {
                max_bytes: MAX_HTTPS_PROXY_BYTES,
            });
        }
        if raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
            return Err(HttpsProxyError::ControlOrWhitespace);
        }
        let parsed = reqwest::Url::parse(raw).map_err(|_| HttpsProxyError::InvalidUrl)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(HttpsProxyError::UnsupportedScheme);
        }
        let host = parsed
            .host_str()
            .filter(|host| !host.is_empty())
            .ok_or(HttpsProxyError::MissingHost)?;
        validate_host(host)?;
        if parsed.port() == Some(0) {
            return Err(HttpsProxyError::InvalidPort);
        }
        if !matches!(parsed.path(), "" | "/")
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(HttpsProxyError::UnexpectedPathOrQuery);
        }
        let authority_raw = raw
            .split_once("://")
            .map(|(_, rest)| rest.split('/').next().unwrap_or(rest))
            .unwrap_or_default();
        let has_at = authority_raw.contains('@');
        if (parsed.password().is_some() || has_at) && parsed.username().is_empty() {
            return Err(HttpsProxyError::MalformedCredentials);
        }
        // `reqwest::Proxy::https` defers `http::Uri` parsing until matcher
        // construction inside `hyper-util`; the strict host, port, and userinfo
        // checks above guarantee the serialized URL is accepted there rather
        // than silently degrading to a direct connection.
        let _ = build_reqwest_proxy(&parsed)?;
        let authenticated = !parsed.username().is_empty() || parsed.password().is_some();
        let authority = match parsed.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        let redacted = if authenticated {
            format!("{}://[redacted]@{authority}", parsed.scheme())
        } else {
            format!("{}://{authority}", parsed.scheme())
        };
        Ok(Self {
            url: parsed,
            redacted,
            authenticated,
        })
    }

    /// The credential-free display form of this proxy URL.
    pub fn redacted(&self) -> &str {
        &self.redacted
    }

    pub(crate) fn to_reqwest_proxy(&self) -> Result<reqwest::Proxy, HttpsProxyError> {
        build_reqwest_proxy(&self.url)
    }
}

/// Ensure `host` is accepted by both `url::Url` and `http::Uri` (IPv6 bracket
/// literal or ASCII hostname/IPv4 bytes only).
fn validate_host(host: &str) -> Result<(), HttpsProxyError> {
    if let Some(ipv6) = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        if ipv6.is_empty()
            || !ipv6
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'))
        {
            return Err(HttpsProxyError::InvalidHost);
        }
        return Ok(());
    }
    if host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        Ok(())
    } else {
        Err(HttpsProxyError::InvalidHost)
    }
}

impl fmt::Display for HttpsProxy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.redacted)
    }
}

impl fmt::Debug for HttpsProxy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpsProxy")
            .field("endpoint", &self.redacted)
            .field("authenticated", &self.authenticated)
            .finish()
    }
}

fn build_reqwest_proxy(url: &reqwest::Url) -> Result<reqwest::Proxy, HttpsProxyError> {
    let proxy = reqwest::Proxy::https(url.clone()).map_err(|_| HttpsProxyError::InvalidUrl)?;
    Ok(proxy.no_proxy(reqwest::NoProxy::from_string(LOOPBACK_NO_PROXY)))
}
