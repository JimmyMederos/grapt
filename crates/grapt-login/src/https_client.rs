//! The bounded HTTP client sign-in exchanges use: platform-verified TLS,
//! 30-second limits, no proxy, no redirects and no idle connections; and the
//! form encoding their token requests send.
use std::sync::Arc;
use std::time::Duration;

use rustls_platform_verifier::BuilderVerifierExt;

/// The client could not be built on this platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unavailable;

/// A bounded client, refusing plaintext unless `https_only` is false.
pub(crate) fn bounded(https_only: bool) -> Result<reqwest::Client, Unavailable> {
    bounded_with(https_only, Duration::from_secs(30), Duration::from_secs(30))
}

/// [`bounded`] with explicit connect and whole-request limits.
pub(crate) fn bounded_with(
    https_only: bool,
    connect: Duration,
    total: Duration,
) -> Result<reqwest::Client, Unavailable> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| Unavailable)?
        .with_platform_verifier()
        .map_err(|_| Unavailable)?
        .with_no_client_auth();
    reqwest::Client::builder()
        .connect_timeout(connect)
        .timeout(total)
        .pool_max_idle_per_host(0)
        .pool_idle_timeout(None)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .https_only(https_only)
        .use_preconfigured_tls(tls)
        .build()
        .map_err(|_| Unavailable)
}

/// `application/x-www-form-urlencoded`, percent-encoding everything outside
/// the unreserved set.
pub(crate) fn form(pairs: &[(&str, &str)]) -> String {
    let encode = |text: &str| {
        text.bytes()
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    char::from(byte).to_string()
                }
                byte => format!("%{byte:02X}"),
            })
            .collect::<String>()
    };
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}
