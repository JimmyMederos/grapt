//! Bounded snapshot-read refusal vocabulary, and the typed read errors that
//! carry it.

use grapt_types::SessionId;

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

impl From<&grapt_store::read_pool::ReadPoolError> for ReadRefusal {
    fn from(error: &grapt_store::read_pool::ReadPoolError) -> Self {
        use grapt_store::read_pool::ReadPoolError;
        match error {
            ReadPoolError::Busy => ReadRefusal::Busy,
            ReadPoolError::Closed
            | ReadPoolError::Poisoned
            | ReadPoolError::Identity(_)
            | ReadPoolError::Replaced
            | ReadPoolError::JournalMode(_)
            | ReadPoolError::Store(_)
            | ReadPoolError::Sqlite(_) => ReadRefusal::Failed,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadProjectionError {
    #[error("{}", ReadRefusal::Busy.detail())]
    CancelledOrExpired,
    #[error("read cancellation mutex is poisoned")]
    Poisoned,
    #[error("{0}")]
    Snapshot(#[source] grapt_store::read_pool::ReadPoolError),
    #[error("{}", ReadRefusal::from(.0).detail())]
    AsyncCheckout(#[source] grapt_store::read_pool::ReadPoolError),
    #[error("{}", writer_detail(.0))]
    Writer(#[source] grapt_store::gateway::GatewayError),
    #[error("history read task failed: {0}")]
    Task(#[source] tokio::task::JoinError),
}

impl ReadProjectionError {
    /// Underlying cause for server diagnostics, without collapsing `ReadPoolError`
    /// or `GatewayError` variants into the generic wire sentence.
    pub(crate) fn log_detail(&self) -> String {
        match self {
            Self::CancelledOrExpired => {
                "read wait deadline expired before snapshot acquisition".to_owned()
            }
            Self::Poisoned => "read cancellation mutex is poisoned".to_owned(),
            Self::Snapshot(error) => format!("snapshot finish failed: {error}"),
            Self::AsyncCheckout(error) => format!("reader checkout failed: {error}"),
            Self::Writer(error) => format!("writer read failed: {error}"),
            Self::Task(error) => format!("blocking read task failed: {error}"),
        }
    }
}

/// A full writer queue is the same retryable wait as a busy reader.
fn writer_detail(error: &grapt_store::gateway::GatewayError) -> String {
    use grapt_store::gateway::GatewayError;
    match error {
        GatewayError::Busy | GatewayError::StorageStalled => ReadRefusal::Busy.detail().to_owned(),
        GatewayError::Closed
        | GatewayError::WriterReentry
        | GatewayError::Panicked
        | GatewayError::ExclusivePanicked
        | GatewayError::LeftOpen
        | GatewayError::OutcomeUnknown
        | GatewayError::Storage(_)
        | GatewayError::SqliteStorage(_)
        | GatewayError::WriterStopped(_)
        | GatewayError::Close(_)
        | GatewayError::Read(_)
        | GatewayError::Start(_) => error.to_string(),
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionInfoError {
    #[error("{0}")]
    Record(#[from] grapt_session::SessionStoreError),
    #[error("{0}")]
    Read(#[from] ReadProjectionError),
    #[error("{0}")]
    HistoryRead(#[from] grapt_session::history::HistoryReadError),
    #[error("{0}")]
    HistoryFold(#[from] grapt_session::history::HistoryError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("session projection is not an object")]
    NotObject,
}

#[derive(Debug, thiserror::Error)]
#[error("Session {session} was committed but its answer could not be read: {source}")]
pub(crate) struct CommittedSessionError {
    session: SessionId,
    #[source]
    source: SessionInfoError,
}

impl CommittedSessionError {
    pub(crate) fn new(session: SessionId, source: SessionInfoError) -> Self {
        Self { session, source }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_detail_keeps_real_underlying_read_projection_causes() {
        let expired = ReadProjectionError::CancelledOrExpired.log_detail();
        assert!(expired.contains("deadline expired"), "{expired}");

        let replaced =
            ReadProjectionError::AsyncCheckout(grapt_store::read_pool::ReadPoolError::Replaced)
                .log_detail();
        assert!(
            replaced.contains("no longer names the open database"),
            "{replaced}"
        );

        let busy = ReadProjectionError::AsyncCheckout(grapt_store::read_pool::ReadPoolError::Busy)
            .log_detail();
        assert!(busy.contains("read capacity is busy"), "{busy}");
    }
}
