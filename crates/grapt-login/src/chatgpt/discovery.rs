//! When a stored account model listing must be fetched again.
//!
//! The backend filters its listing by the client version a request reports,
//! so a listing fetched under an older version can lack models this build runs.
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
