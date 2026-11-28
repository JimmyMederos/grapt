//! Bounded snapshot-read refusal vocabulary.

/// A capacity wait is its own variant rather than prose in a `String`, because the
/// route answers it with 503 and `Retry-After` and a caller must be able to tell it
/// from a bad request without matching a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadRefusal {
    /// The reader was busy for the whole wait. Transient: retry.
    Busy,
    /// Anything else: an unreadable store, a poisoned lock, a replaced database.
    Failed,
}

impl ReadRefusal {
    /// The sentence a caller turns into its own refusal type.
    ///
    /// Kept as a method so the text lives beside the classification, and so the
    /// two can never disagree about which refusals are retryable.
    pub(crate) fn detail(self) -> &'static str {
        match self {
            // The user-visible wording callers already route on; the change is
            // that its retryable meaning is now carried by the variant.
            ReadRefusal::Busy => "history read deadline expired; retry the request",
            ReadRefusal::Failed => "history read is unavailable",
        }
    }
}
