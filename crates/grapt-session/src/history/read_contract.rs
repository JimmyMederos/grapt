//! Shared bounds and typed refusals for durable history reads.
use super::model::HistoryError;
use grapt_store::history_visibility::VisibilityError;

/// The safety bound on durable rows one history read folds (SC-REL-03).
///
/// A Session's log grows without limit, and a read that folded all of it would
/// make `history` cost whatever the conversation has cost so far. The page is
/// bounded in ROWS; the bytes inside each row are already bounded by the
/// artifact contract, because content items carry references rather than
/// payloads.
pub const MAX_HISTORY_ROWS: usize = 50_000;

/// The bound on the row data one history read holds, summed over its rows and
/// checked as each row is read, so a window of valid but large rows is a
/// typed refusal before it is held rather than after (SC-COMPACT-01).
pub const MAX_HISTORY_DATA_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum HistoryReadError {
    #[error(transparent)]
    Visibility(VisibilityError),
    #[error("history read failed for {session}: {source}")]
    Store {
        session: String,
        #[source]
        source: rusqlite::Error,
    },
    #[error(
        "session {session} has more than {} durable rows; a bounded history read \
         cannot answer truthfully",
        MAX_HISTORY_ROWS
    )]
    TooLong { session: String },
    #[error(
        "session {session} has more than {limit} durable tool-call rows; the continuation page cannot answer truthfully"
    )]
    ToolCallPageTooLong { session: String, limit: usize },
    #[error(
        "session {session} window has more than {limit} durable rows; the bounded windowed history read cannot answer truthfully"
    )]
    WindowTooLong { session: String, limit: usize },
    #[error(
        "session {session} window data exceeds the {limit}-byte bound; the bounded windowed history read cannot answer truthfully"
    )]
    WindowDataTooLong { session: String, limit: usize },
    #[error("session {session} attempt {attempt} has too many durable usage observations")]
    AttemptUsageTooLong { session: String, attempt: String },
    /// A stored row belonging to a kind this fold OWNS could not be read at
    /// all — its type, its sequence or its data is not what the store may hold.
    ///
    /// Evidence-bearing on purpose: the sequence locates the row, and the kind
    /// says which contract was violated. Before this variant existed the same
    /// row was silently skipped, so durable corruption in the middle of a
    /// transcript surfaced as a shorter transcript and a success.
    #[error("session {session} has a corrupt durable row at seq {seq} ({kind}): {reason}")]
    Corrupt {
        session: String,
        seq: i64,
        kind: String,
        reason: String,
    },
    #[error(transparent)]
    Fold(#[from] HistoryError),
}

pub(super) const CALL_BATCH_SIZE: usize = grapt_store::session_event_queries::batch::TARGETS;
