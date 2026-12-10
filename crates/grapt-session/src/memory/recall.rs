//! Bounded case-insensitive recall across workspace-scoped persisted root sessions.

use std::path::Path;

use grapt_store::artifact::{ArtifactStore, ReadBudget};
use grapt_store::EventStore;
use grapt_types::memory::{
    extract_snippet, strip_windows_verbatim_prefix, validate_query, workspace_canonical_key,
    MAX_SEARCH_HITS, MAX_SEARCH_OUTPUT_BYTES, MAX_SNIPPET_BYTES,
};
use grapt_types::{ArtifactRef, ContentKind, LocationRef, SessionId};

use crate::{
    ParentFilter, SessionHistoryStore, SessionListCriteria, SessionListDirection,
    SessionListLimits, SessionListOrder, SessionListScope, SessionListStore,
};

use super::{
    SessionRecallBudget, SessionRecallError, SessionRecallHit, SessionRecallResult,
    SessionRecallSource,
};

const MAX_RECALL_SESSIONS: usize = 32;
const MAX_USER_ROWS_PER_SESSION: usize = 64;
const MAX_ASSISTANT_MESSAGES_PER_SESSION: usize = 32;
const MAX_TEXT_SCAN_BYTES: usize = 32 * 1024;
const MAX_TOTAL_ARTIFACTS: usize = 64;
const MAX_TOTAL_ARTIFACT_BYTES: usize = 512 * 1024;
const MAX_HISTORY_FOLD_ROWS: usize = 512;
const MAX_HISTORY_FOLD_BYTES: usize = 1_048_576;
const ENVELOPE_OVERHEAD_BYTES: usize = 160;

struct SearchAccumulator<'a> {
    hits: Vec<SessionRecallHit>,
    total_hits: usize,
    bytes_used: usize,
    truncated: bool,
    skipped_sources: usize,
    artifacts_read: usize,
    artifact_bytes_read: usize,
    deadline_exceeded: &'a dyn Fn() -> bool,
}

impl<'a> SearchAccumulator<'a> {
    fn new(query: &str, budget: SessionRecallBudget<'a>) -> Self {
        let initial_bytes = if budget.initial_bytes > 0 {
            budget.initial_bytes
        } else {
            let encoded_query = serde_json::to_vec(query)
                .map_or_else(|_| query.len().saturating_mul(6), |buf| buf.len());
            ENVELOPE_OVERHEAD_BYTES.saturating_add(encoded_query)
        };
        Self {
            hits: Vec::new(),
            total_hits: budget.initial_hits,
            bytes_used: initial_bytes,
            truncated: budget.initial_hits >= MAX_SEARCH_HITS
                || initial_bytes >= MAX_SEARCH_OUTPUT_BYTES,
            skipped_sources: 0,
            artifacts_read: 0,
            artifact_bytes_read: 0,
            deadline_exceeded: budget.deadline_exceeded,
        }
    }

    fn is_output_full(&self) -> bool {
        self.total_hits >= MAX_SEARCH_HITS || self.bytes_used >= MAX_SEARCH_OUTPUT_BYTES
    }

    fn check_deadline(&mut self) -> bool {
        if (self.deadline_exceeded)() {
            self.mark_skipped();
            return true;
        }
        false
    }

    fn mark_skipped(&mut self) {
        self.truncated = true;
        self.skipped_sources = self.skipped_sources.saturating_add(1);
    }

    fn push(&mut self, hit: SessionRecallHit) -> bool {
        if self.total_hits >= MAX_SEARCH_HITS {
            self.truncated = true;
            return false;
        }
        let encoded = serde_json::to_vec(&hit).map_or(MAX_SEARCH_OUTPUT_BYTES, |buf| buf.len() + 2);
        if self.bytes_used.saturating_add(encoded) > MAX_SEARCH_OUTPUT_BYTES {
            self.truncated = true;
            return false;
        }
        self.bytes_used = self.bytes_used.saturating_add(encoded);
        self.total_hits = self.total_hits.saturating_add(1);
        self.hits.push(hit);
        true
    }

    fn can_read_artifact(&mut self, length: u64) -> bool {
        if self.check_deadline() {
            return false;
        }
        let Ok(len) = usize::try_from(length) else {
            self.mark_skipped();
            return false;
        };
        if len > MAX_TEXT_SCAN_BYTES
            || self.artifacts_read >= MAX_TOTAL_ARTIFACTS
            || self.artifact_bytes_read.saturating_add(len) > MAX_TOTAL_ARTIFACT_BYTES
        {
            self.mark_skipped();
            return false;
        }
        self.artifacts_read = self.artifacts_read.saturating_add(1);
        self.artifact_bytes_read = self.artifact_bytes_read.saturating_add(len);
        true
    }

    fn finish(self) -> SessionRecallResult {
        SessionRecallResult {
            truncated: self.truncated,
            skipped_sources: self.skipped_sources,
            hits: self.hits,
        }
    }
}

pub(super) fn search_sessions(
    event_store: &mut EventStore,
    artifacts: &impl ArtifactStore,
    workspace_root: &Path,
    raw_query: &str,
    exclude_session: Option<&SessionId>,
    budget: SessionRecallBudget<'_>,
) -> Result<SessionRecallResult, SessionRecallError> {
    let query = validate_query(raw_query).ok_or(SessionRecallError::InvalidQuery)?;
    let mut acc = SearchAccumulator::new(query, budget);
    if !acc.is_output_full() {
        collect_session_hits(
            event_store,
            artifacts,
            workspace_root,
            query,
            exclude_session,
            &mut acc,
        )?;
    }
    Ok(acc.finish())
}

fn collect_session_hits(
    event_store: &mut EventStore,
    artifacts: &impl ArtifactStore,
    workspace_root: &Path,
    query: &str,
    exclude_session: Option<&SessionId>,
    acc: &mut SearchAccumulator<'_>,
) -> Result<(), SessionRecallError> {
    if !has_table(event_store.connection(), "session_list_projection")? {
        return Ok(());
    }
    let canonical =
        std::fs::canonicalize(workspace_root).map_err(SessionRecallError::WorkspaceRoot)?;
    let canonical_str = canonical
        .to_str()
        .ok_or(SessionRecallError::WorkspacePathUtf8)?;
    let expected_key = workspace_canonical_key(canonical_str);
    let location_dir = strip_windows_verbatim_prefix(canonical_str);
    let location = LocationRef::new(location_dir.as_ref(), None)?;
    let criteria = SessionListCriteria::new(
        SessionListScope::Directory(location),
        None,
        None,
        ParentFilter::Root,
        SessionListOrder::Descending,
        SessionListDirection::Next,
        None,
        MAX_RECALL_SESSIONS + 1,
        SessionListLimits::production(),
    )?;

    let page = SessionListStore::over(event_store).list(&criteria)?;
    if page.continue_after().is_some() || page.items().len() > MAX_RECALL_SESSIONS {
        acc.mark_skipped();
    }
    if !page.degraded().is_empty() {
        acc.truncated = true;
        acc.skipped_sources = acc.skipped_sources.saturating_add(page.degraded().len());
    }

    for item in page.items().iter().take(MAX_RECALL_SESSIONS) {
        if acc.is_output_full() || acc.check_deadline() {
            break;
        }
        if workspace_canonical_key(&item.directory) != expected_key {
            continue;
        }
        let session_id = item.key.session_id();
        if exclude_session == Some(session_id) {
            continue;
        }
        let updated_ms = u64::try_from(item.key.updated_ms().value()).unwrap_or(0);
        if let Some(snippet) = extract_snippet(&item.title, query, MAX_SNIPPET_BYTES) {
            if !acc.push(SessionRecallHit {
                source: SessionRecallSource::SessionTitle,
                session_id: session_id.as_str().to_owned(),
                timestamp_ms: updated_ms,
                snippet,
            }) {
                break;
            }
        }
        search_session_users(event_store, session_id, updated_ms, query, acc)?;
        if acc.is_output_full() || acc.check_deadline() {
            break;
        }
        search_session_assistants(event_store, artifacts, session_id, updated_ms, query, acc);
    }
    Ok(())
}

fn search_session_users(
    event_store: &EventStore,
    session_id: &SessionId,
    updated_ms: u64,
    query: &str,
    acc: &mut SearchAccumulator<'_>,
) -> Result<(), SessionRecallError> {
    let conn = event_store.connection();
    if !has_table(conn, "session_message")? {
        return Ok(());
    }
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(conn, session_id)?.sql("seq");
    let max_bytes = i64::try_from(MAX_TEXT_SCAN_BYTES).unwrap_or(32_768);
    let row_cap = i64::try_from(MAX_USER_ROWS_PER_SESSION + 1).unwrap_or(65);
    let sql = format!(
        "SELECT CASE WHEN octet_length(text) <= ?2 THEN text ELSE NULL END,
                octet_length(text) > ?2 AS oversized
         FROM session_message
         WHERE session_id = ?1 AND type = 'user' AND {visible}
           AND text IS NOT NULL
         ORDER BY seq DESC LIMIT ?3"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map((session_id.as_str(), max_bytes, row_cap), |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
    })?;
    for (seen, row) in rows.enumerate() {
        if acc.check_deadline() {
            break;
        }
        if seen >= MAX_USER_ROWS_PER_SESSION {
            acc.mark_skipped();
            break;
        }
        let Ok((maybe_text, oversized)) = row else {
            acc.mark_skipped();
            continue;
        };
        if oversized != 0 {
            acc.mark_skipped();
            continue;
        }
        let Some(text) = maybe_text else {
            acc.mark_skipped();
            continue;
        };
        if let Some(snippet) = extract_snippet(&text, query, MAX_SNIPPET_BYTES) {
            let hit = SessionRecallHit {
                source: SessionRecallSource::SessionUser,
                session_id: session_id.as_str().to_owned(),
                timestamp_ms: updated_ms,
                snippet,
            };
            if !acc.push(hit) {
                break;
            }
        }
    }
    Ok(())
}

fn search_session_assistants(
    event_store: &EventStore,
    artifacts: &impl ArtifactStore,
    session_id: &SessionId,
    fallback_ms: u64,
    query: &str,
    acc: &mut SearchAccumulator<'_>,
) {
    let Ok(history) = SessionHistoryStore::over(event_store).fold_bounded(
        session_id,
        MAX_HISTORY_FOLD_ROWS,
        MAX_HISTORY_FOLD_BYTES,
    ) else {
        acc.mark_skipped();
        return;
    };
    let Ok(messages) = history.messages() else {
        acc.mark_skipped();
        return;
    };
    if messages.len() > MAX_ASSISTANT_MESSAGES_PER_SESSION {
        acc.mark_skipped();
    }
    for message in messages
        .iter()
        .rev()
        .take(MAX_ASSISTANT_MESSAGES_PER_SESSION)
    {
        if acc.is_output_full() || acc.check_deadline() {
            break;
        }
        let Some(content) = &message.content else {
            continue;
        };
        let timestamp_ms = message
            .updated_ms
            .and_then(|ms| u64::try_from(ms).ok())
            .unwrap_or(fallback_ms);
        for held in content.items() {
            if acc.is_output_full() {
                break;
            }
            if !matches!(held.item.kind(), ContentKind::Text) {
                continue;
            }
            let reference = held.item.payload();
            if !acc.can_read_artifact(reference.length()) {
                continue;
            }
            let Some(text) = read_artifact_snippet_source(artifacts, reference) else {
                acc.mark_skipped();
                continue;
            };
            if let Some(snippet) = extract_snippet(&text, query, MAX_SNIPPET_BYTES) {
                if !acc.push(SessionRecallHit {
                    source: SessionRecallSource::SessionAssistant,
                    session_id: session_id.as_str().to_owned(),
                    timestamp_ms,
                    snippet,
                }) {
                    break;
                }
            }
        }
    }
}

fn read_artifact_snippet_source(
    artifacts: &impl ArtifactStore,
    reference: &ArtifactRef,
) -> Option<String> {
    let cap = u64::try_from(MAX_TEXT_SCAN_BYTES).ok()?;
    if reference.length() > cap {
        return None;
    }
    let budget = ReadBudget::new(cap)?;
    let mut offset = 0u64;
    let mut bytes = Vec::new();
    loop {
        let page = artifacts.fetch(reference, offset, budget).ok()?;
        if bytes.len().saturating_add(page.bytes().len()) > MAX_TEXT_SCAN_BYTES {
            return None;
        }
        bytes.extend_from_slice(page.bytes());
        match page.next_offset() {
            Some(next) => offset = next,
            None => break,
        }
    }
    String::from_utf8(bytes).ok()
}

fn has_table(conn: &rusqlite::Connection, table: &str) -> Result<bool, SessionRecallError> {
    let found: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .map_or_else(
            |error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(SessionRecallError::Sqlite(other)),
            },
            |name| Ok(Some(name)),
        )?;
    Ok(found.is_some())
}
