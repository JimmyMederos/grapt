//! The ChatGPT sign-in service's bounded HTTPS client.
use super::{SignInClient, SignInError};

pub fn production_client() -> Result<SignInClient, SignInError> {
    bounded_client(true)
}

pub(crate) fn bounded_client(https_only: bool) -> Result<SignInClient, SignInError> {
    crate::https_client::bounded(https_only)
        .map_err(|_| SignInError::Request("the ChatGPT sign-in service"))
}

/// Explicit plaintext issuer fixture, unavailable in ordinary product builds.
#[cfg(feature = "loopback-testkit")]
pub fn loopback_client(issuer: &str) -> Result<SignInClient, SignInError> {
    if issuer.len() > 2048 {
        return Err(SignInError::Malformed("fixture issuer"));
    }
    let url = reqwest::Url::parse(issuer).map_err(|_| SignInError::Malformed("fixture issuer"))?;
    if url.scheme() != "http"
        || !url
            .host_str()
            .and_then(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|address| address.is_loopback())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(SignInError::Malformed("fixture issuer"));
    }
    bounded_client(false)
}

// When a stored account model listing must be fetched again.
use grapt_types::CODEX_COMPATIBILITY_VERSION;
use serde_json::{Map, Value};

/// When the listing was fetched, in Unix milliseconds.
pub const FETCHED_AT_FIELD: &str = "secode_fetched_at_ms";
/// The client version the listing was fetched under.
pub const CLIENT_VERSION_FIELD: &str = "secode_client_version";
/// How long a listing counts as current before it is fetched again.
pub const DISCOVERY_FRESH_FOR_MS: i64 = 24 * 60 * 60 * 1000;

/// Record when, and under which client version, `listing` was fetched.
pub fn stamp_discovery(listing: &mut Map<String, Value>, fetched_at_ms: i64) {
    listing.insert(FETCHED_AT_FIELD.into(), fetched_at_ms.into());
    listing.insert(
        CLIENT_VERSION_FIELD.into(),
        CODEX_COMPATIBILITY_VERSION.into(),
    );
}

/// Whether `listing` was fetched under this build's client version within the
/// last day. A listing missing either stamp, or stamped in the future, is not.
pub fn discovery_is_current(listing: &Value, now_ms: i64) -> bool {
    let version = listing.get(CLIENT_VERSION_FIELD).and_then(Value::as_str);
    let age = listing
        .get(FETCHED_AT_FIELD)
        .and_then(Value::as_i64)
        .and_then(|fetched| now_ms.checked_sub(fetched));
    version == Some(CODEX_COMPATIBILITY_VERSION)
        && age.is_some_and(|age| (0..DISCOVERY_FRESH_FOR_MS).contains(&age))
}
