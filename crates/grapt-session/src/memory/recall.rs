//! Bounded case-insensitive recall across workspace memory files and persisted
//! workspace-scoped sessions.

use std::path::Path;

use grapt_store::artifact::{ArtifactStore, ReadBudget};
use grapt_store::EventStore;
use grapt_types::memory::{
    extract_snippet, validate_query, workspace_canonical_key, MAX_SEARCH_HITS,
    MAX_SEARCH_OUTPUT_BYTES, MAX_SNIPPET_BYTES,
};
use grapt_types::{ArtifactRef, ContentKind, LocationRef, SessionId};

use crate::{
    ParentFilter, SessionHistoryStore, SessionListCriteria, SessionListDirection,
    SessionListLimits, SessionListOrder, SessionListScope, SessionListStore,
};

use super::{
    MemoryError, MemoryName, MemorySearchHit, MemorySearchResult, MemorySearchSource, MemoryStore,
};

const MAX_RECALL_SESSIONS: usize = 32;
const MAX_USER_ROWS_PER_SESSION: i64 = 64;
const MAX_ASSISTANT_MESSAGES_PER_SESSION: usize = 32;
const MAX_TEXT_SCAN_BYTES: usize = 32 * 1024;
const MAX_HISTORY_FOLD_ROWS: usize = 512;
const MAX_HISTORY_FOLD_BYTES: usize = 1_048_576;
const ENVELOPE_OVERHEAD_BYTES: usize = 128;

struct SearchAccumulator {
    query: String,
    hits: Vec<MemorySearchHit>,
    bytes_used: usize,
    truncated: bool,
}

impl SearchAccumulator {
    fn new(query: &str) -> Self {
        Self {
            query: query.to_owned(),
            hits: Vec::new(),
            bytes_used: ENVELOPE_OVERHEAD_BYTES.saturating_add(query.len()),
            truncated: false,
        }
    }

    fn is_full(&self) -> bool {
        self.truncated
    }

    fn push(&mut self, hit: MemorySearchHit) -> bool {
        if self.hits.len() >= MAX_SEARCH_HITS {
            self.truncated = true;
            return false;
        }
        let encoded = serde_json::to_vec(&hit).map_or(MAX_SEARCH_OUTPUT_BYTES, |buf| buf.len() + 2);
        if self.bytes_used.saturating_add(encoded) > MAX_SEARCH_OUTPUT_BYTES {
            self.truncated = true;
            return false;
        }
        self.bytes_used = self.bytes_used.saturating_add(encoded);
        self.hits.push(hit);
        true
    }

    fn finish(self) -> MemorySearchResult {
        MemorySearchResult {
            query: self.query,
            truncated: self.truncated,
            hits: self.hits,
        }
    }
}

#[cfg(test)]
pub(super) fn search_memories(
    memory: &MemoryStore,
    raw_query: &str,
) -> Result<MemorySearchResult, MemoryError> {
    let query = validate_query(raw_query).ok_or(MemoryError::InvalidQuery)?;
    let mut acc = SearchAccumulator::new(query);
    collect_memory_hits(memory, query, &mut acc)?;
    Ok(acc.finish())
}

pub(super) fn search_with_sessions(
    memory: &MemoryStore,
    event_store: &mut EventStore,
    artifacts: &impl ArtifactStore,
    workspace_root: &Path,
    raw_query: &str,
    exclude_session: Option<&SessionId>,
) -> Result<MemorySearchResult, MemoryError> {
    let query = validate_query(raw_query).ok_or(MemoryError::InvalidQuery)?;
    let mut acc = SearchAccumulator::new(query);
    collect_memory_hits(memory, query, &mut acc)?;
    if !acc.is_full() {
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

fn collect_memory_hits(
    memory: &MemoryStore,
    query: &str,
    acc: &mut SearchAccumulator,
) -> Result<(), MemoryError> {
    let entries = memory.list()?;
    let lowered = query.to_lowercase();
    for entry in entries {
        if acc.is_full() {
            break;
        }
        let name = MemoryName::parse(&entry.name)?;
        let Some(file) = memory.read(&name)? else {
            continue;
        };
        let snippet = extract_snippet(&file.content, query, MAX_SNIPPET_BYTES).or_else(|| {
            file.name
                .to_lowercase()
                .contains(&lowered)
                .then(|| first_line_preview(&file.content))
        });
        if let Some(snippet) = snippet {
            let hit = MemorySearchHit {
                source: MemorySearchSource::Memory,
                name: Some(file.name),
                session_id: None,
                timestamp_ms: file.updated_ms,
                snippet,
            };
            if !acc.push(hit) {
                break;
            }
        }
    }
    Ok(())
}

fn collect_session_hits(
    event_store: &mut EventStore,
    artifacts: &impl ArtifactStore,
    workspace_root: &Path,
    query: &str,
    exclude_session: Option<&SessionId>,
    acc: &mut SearchAccumulator,
) -> Result<(), MemoryError> {
    if !has_table(event_store.connection(), "session_list_projection")? {
        return Ok(());
    }
    let canonical = std::fs::canonicalize(workspace_root).map_err(MemoryError::WorkspaceRoot)?;
    let canonical_str = canonical.to_str().ok_or(MemoryError::WorkspacePathUtf8)?;
    let expected_key = workspace_canonical_key(canonical_str);
    let location = LocationRef::new(canonical_str, None)
        .map_err(|error| MemoryError::SessionRecall(error.to_string()))?;
    let criteria = SessionListCriteria::new(
        SessionListScope::Directory(location),
        None,
        None,
        ParentFilter::Any,
        SessionListOrder::Descending,
        SessionListDirection::Next,
        None,
        MAX_RECALL_SESSIONS,
        SessionListLimits::production(),
    )
    .map_err(|error| MemoryError::SessionRecall(error.to_string()))?;

    let page = SessionListStore::over(event_store)
        .list(&criteria)
        .map_err(|error| MemoryError::SessionRecall(error.to_string()))?;

    for item in page.items() {
        if acc.is_full() {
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
            if !acc.push(MemorySearchHit {
                source: MemorySearchSource::SessionTitle,
                name: None,
                session_id: Some(session_id.as_str().to_owned()),
                timestamp_ms: updated_ms,
                snippet,
            }) {
                break;
            }
        }
        search_session_users(event_store, session_id, updated_ms, query, acc)?;
        if acc.is_full() {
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
    acc: &mut SearchAccumulator,
) -> Result<(), MemoryError> {
    let conn = event_store.connection();
    if !has_table(conn, "session_message")? {
        return Ok(());
    }
    let visible = grapt_store::history_visibility::HistoryVisibility::read(conn, session_id)
        .map_err(|error| MemoryError::SessionRecall(error.to_string()))?
        .sql("seq");
    let max_bytes = i64::try_from(MAX_TEXT_SCAN_BYTES).unwrap_or(32_768);
    let sql = format!(
        "SELECT text FROM session_message
         WHERE session_id = ?1 AND type = 'user' AND {visible}
           AND text IS NOT NULL
           AND length(CAST(text AS BLOB)) <= ?2
         ORDER BY seq DESC LIMIT ?3"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|error| MemoryError::SessionRecall(error.to_string()))?;
    let rows = stmt
        .query_map(
            (session_id.as_str(), max_bytes, MAX_USER_ROWS_PER_SESSION),
            |row| row.get::<_, String>(0),
        )
        .map_err(|error| MemoryError::SessionRecall(error.to_string()))?;
    for row in rows {
        let Ok(text) = row else {
            continue;
        };
        if let Some(snippet) = extract_snippet(&text, query, MAX_SNIPPET_BYTES) {
            let hit = MemorySearchHit {
                source: MemorySearchSource::SessionUser,
                name: None,
                session_id: Some(session_id.as_str().to_owned()),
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
    acc: &mut SearchAccumulator,
) {
    let Ok(history) = SessionHistoryStore::over(event_store).fold_bounded(
        session_id,
        MAX_HISTORY_FOLD_ROWS,
        MAX_HISTORY_FOLD_BYTES,
    ) else {
        return;
    };
    let Ok(messages) = history.messages() else {
        return;
    };
    for message in messages
        .iter()
        .rev()
        .take(MAX_ASSISTANT_MESSAGES_PER_SESSION)
    {
        if acc.is_full() {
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
            if acc.is_full() {
                break;
            }
            if !matches!(held.item.kind(), ContentKind::Text) {
                continue;
            }
            let Some(text) = read_artifact_snippet_source(artifacts, held.item.payload()) else {
                continue;
            };
            if let Some(snippet) = extract_snippet(&text, query, MAX_SNIPPET_BYTES) {
                if !acc.push(MemorySearchHit {
                    source: MemorySearchSource::SessionAssistant,
                    name: None,
                    session_id: Some(session_id.as_str().to_owned()),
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

fn has_table(conn: &rusqlite::Connection, table: &str) -> Result<bool, MemoryError> {
    let found: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .map_or_else(
            |error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(MemoryError::SessionRecall(other.to_string())),
            },
            |name| Ok(Some(name)),
        )?;
    Ok(found.is_some())
}

fn first_line_preview(content: &str) -> String {
    let first = content
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut end = first.len().min(MAX_SNIPPET_BYTES);
    while end > 0 && !first.is_char_boundary(end) {
        end -= 1;
    }
    first[..end].to_owned()
}
