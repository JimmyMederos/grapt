//! Bounded, workspace-scoped cross-session recall over persisted session
//! titles, visible user messages, and assistant text artifacts.

mod recall;
#[cfg(test)]
mod tests;

use std::fmt;
use std::path::Path;

use grapt_store::artifact::ArtifactStore;
use grapt_store::history_visibility::VisibilityError;
use grapt_store::EventStore;
use grapt_types::{LocationRefError, SessionId};
use serde::Serialize;

use crate::SessionListError;

pub use grapt_types::memory::{
    MAX_QUERY_BYTES, MAX_SEARCH_HITS, MAX_SEARCH_OUTPUT_BYTES, MAX_SNIPPET_BYTES,
};

#[derive(Debug, thiserror::Error)]
pub enum SessionRecallError {
    #[error("search query must be a nonempty UTF-8 string of at most {MAX_QUERY_BYTES} bytes")]
    InvalidQuery,
    #[error("workspace root cannot be resolved: {0}")]
    WorkspaceRoot(#[source] std::io::Error),
    #[error("workspace root is not valid UTF-8")]
    WorkspacePathUtf8,
    #[error("workspace location is invalid: {0}")]
    Location(#[from] LocationRefError),
    #[error("workspace session listing failed: {0}")]
    List(#[from] SessionListError),
    #[error("session history visibility lookup failed: {0}")]
    Visibility(#[from] VisibilityError),
    #[error("workspace session query failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRecallSource {
    SessionTitle,
    SessionUser,
    SessionAssistant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionRecallHit {
    pub source: SessionRecallSource,
    pub session_id: String,
    pub timestamp_ms: u64,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecallResult {
    pub truncated: bool,
    pub skipped_sources: usize,
    pub hits: Vec<SessionRecallHit>,
}

/// Shared hit, output-byte, and wall-clock budgets carried into session recall
/// after filesystem memory search has already run outside the SQLite reader.
pub struct SessionRecallBudget<'a> {
    pub initial_hits: usize,
    pub initial_bytes: usize,
    pub deadline_exceeded: &'a dyn Fn() -> bool,
}

impl fmt::Debug for SessionRecallBudget<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionRecallBudget")
            .field("initial_hits", &self.initial_hits)
            .field("initial_bytes", &self.initial_bytes)
            .finish_non_exhaustive()
    }
}

/// Bounded case-insensitive recall across recent root sessions in `workspace_root`.
pub fn search_sessions(
    event_store: &mut EventStore,
    artifacts: &impl ArtifactStore,
    workspace_root: &Path,
    query: &str,
    exclude_session: Option<&SessionId>,
    budget: SessionRecallBudget<'_>,
) -> Result<SessionRecallResult, SessionRecallError> {
    recall::search_sessions(
        event_store,
        artifacts,
        workspace_root,
        query,
        exclude_session,
        budget,
    )
}
