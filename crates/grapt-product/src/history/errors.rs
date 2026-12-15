//! Typed domain errors for public history row decoding and rendering.

#[derive(Debug, thiserror::Error)]
pub(crate) enum SystemRowError {
    #[error("{0}")]
    Decode(#[source] serde_json::Error),
    #[error("{0}")]
    Encode(#[source] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PromotedRowError {
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("selected promoted input is absent")]
    MissingPromotedInput,
    #[error("{0}")]
    Encode(#[from] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RowRenderError {
    #[error("{0}")]
    Compaction(#[from] crate::history_compaction::CompactionHistoryError),
    #[error("history row {id}: {source}")]
    Row {
        id: String,
        #[source]
        source: Box<RowRenderError>,
    },
    #[error("{0}")]
    Assistant(#[from] crate::history_json::AssistantJsonError),
    #[error("compaction recent lineage was not read")]
    MissingCompactionRecent,
    #[error("{0}")]
    CheckJson(#[from] serde_json::Error),
    #[error("history row {0} rendered under another id")]
    IdMismatch(String),
    #[error("{0}")]
    Omitted(#[from] super::omitted::OmittedAnnotationError),
}

/// Why a direct shell command has no public row.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ShellRowError {
    #[error("shell output size is out of range: {0}")]
    Size(#[from] std::num::TryFromIntError),
    #[error("shell row does not match its contract: {0}")]
    Contract(#[source] serde_json::Error),
    #[error("shell row could not be encoded: {0}")]
    Encode(#[from] serde_json::Error),
}
