//! Classify history-owned durable rows before folding them.
use serde_json::Value;

/// The durable kind NAMES this fold owns.
///
/// One list, consulted by [`super::MessageHistory::apply`] for the version match and
/// by [`super::SessionHistoryStore::fold`] for the ownership question, because two
/// lists would drift and the drift would be invisible: a name dropped from the
/// fold's list becomes a row that skips rather than a row that fails.
pub const OWNED_KINDS: &[&str] = &[
    "session.assistant-message.opened",
    "session.content-block.opened",
    "session.content.appended",
    "session.usage.observed",
    "session.step.ended",
    "session.step.failed",
];

/// Kinds the fold reads only as evidence for a binding it owns, without owning
/// them: they are not version-strict here. A fork copies them with its tool
/// history (`lifecycle::FORK_TOOL_KINDS`), not as owned history. A tool
/// terminal binds a tool-only retry attempt to its Step message.
pub(crate) const BINDING_EVIDENCE_KINDS: &[&str] = &["session.tool.terminal"];

/// Whether this fold owns the named kind, at ANY version.
pub(super) fn owns_kind(name: &str) -> bool {
    OWNED_KINDS.contains(&name)
}

/// One stored row the fold may read: its split kind, sequence and JSON data.
pub(super) struct ClassifiedRow<'a> {
    pub(super) name: &'a str,
    pub(super) version: u32,
    pub(super) seq: u64,
    pub(super) value: Value,
}

/// Whether a stored `type` belongs to a kind this fold owns, at any version or
/// even with an unparsable one.
///
/// This is the ownership question alone, splitting the same way
/// [`classify_row`] does, so a caller that must decide "can this row become a
/// named gap" cannot drift from the fold's own answer. It is not the question
/// "does this fold read the row": binding evidence is read without being owned.
pub(super) fn owned_kind(versioned: &str) -> bool {
    match versioned.rsplit_once('.') {
        Some((name, version)) => {
            owns_kind(name) || (version.parse::<u32>().is_err() && owns_kind(versioned))
        }
        None => owns_kind(versioned),
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum StoredRowError {
    #[error("the stored type carries no version suffix")]
    MissingVersion,
    #[error("the stored type has no numeric version")]
    InvalidVersion(#[source] std::num::ParseIntError),
    #[error("the stored sequence is {0}")]
    NegativeSequence(i64),
    #[error("the stored data is not JSON")]
    Json(#[source] serde_json::Error),
}

/// The owner's single decision about one stored row: read it, skip it, or
/// refuse it as `(kind, reason)`.
///
/// Every history reader asks this one function, because a second copy is how
/// the accounting reader once came to refuse rows the fold deliberately skips
/// (an owned name at another era's version) and to demand versions on kinds
/// the fold does not own at all.
pub(super) fn classify_row<'a>(
    versioned: &'a str,
    seq: i64,
    data: &str,
) -> Result<Option<ClassifiedRow<'a>>, (String, StoredRowError)> {
    // Parse the KIND first, and decide ownership before deciding
    // readability. An earlier revision did the opposite: every failure
    // to split, parse or decode simply `continue`d, so a corrupted
    // `session.content.appended.1` row vanished and the caller received
    // a SHORTER transcript reported as a successful read. A row this
    // fold owns is never allowed to disappear; only a genuinely unowned
    // kind may be skipped.
    let Some((name, version)) = versioned.rsplit_once('.') else {
        if owns_kind(versioned) {
            return Err((versioned.to_owned(), StoredRowError::MissingVersion));
        }
        return Ok(None);
    };
    let version = match version.parse::<u32>() {
        Ok(version) => version,
        // `owns_kind` is asked about BOTH readings because an owned
        // name stored with no version at all — `session.step.ended` —
        // splits into a name this fold does not own and a "version"
        // that is not a number. Testing only the split reading would
        // let that row skip.
        Err(source) if owns_kind(name) || owns_kind(versioned) => {
            return Err((versioned.to_owned(), StoredRowError::InvalidVersion(source)))
        }
        Err(_) => return Ok(None),
    };
    // Mapping a negative sequence to zero — as an earlier revision did — put
    // the row at the head of the fold and made a corrupt sequence look like
    // the first fact the Session ever wrote.
    let Ok(seq_value) = u64::try_from(seq) else {
        if owns_kind(name) {
            return Err((name.to_owned(), StoredRowError::NegativeSequence(seq)));
        }
        return Ok(None);
    };
    let value = match serde_json::from_str::<Value>(data) {
        Ok(value) => value,
        Err(source) if owns_kind(name) => {
            return Err((name.to_owned(), StoredRowError::Json(source)))
        }
        Err(_) => return Ok(None),
    };
    Ok(Some(ClassifiedRow {
        name,
        version,
        seq: seq_value,
        value,
    }))
}

// The accounting reader owns these payloads. Assistant history still counts
// their rows, but never materializes their fingerprint arrays as conversation.
pub(super) const REQUEST_CACHE_KIND: &str = "session.request.cache.1";
pub(super) const REQUEST_CACHE_KIND_V2: &str = "session.request.cache.2";

pub(super) fn is_request_cache_kind(versioned: &str) -> bool {
    versioned == REQUEST_CACHE_KIND || versioned == REQUEST_CACHE_KIND_V2
}
