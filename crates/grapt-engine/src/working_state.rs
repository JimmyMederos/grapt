//! Out-of-prompt deterministic working-state ledger projected read-only from
//! visible durable session events.
//!
//! Never injected into system prompts or request prefixes. Tracks:
//! - `observed_reads`: complete, untruncated file reads in the active
//!   uncompacted/untrimmed epoch (eligible for duplicate-read pointer receipts
//!   while unchanged on disk);
//! - `prior_epoch_reads`: pre-compaction, pre-trim, or truncated file reads
//!   (used strictly for stale-file comparison, never for pointer suppression);
//! - `active_edits`: latest post-edit SHA-256 digests per canonical file path
//!   across top-level and nested CodeMode file mutations.

mod extract;
pub use extract::{canonical_path_key, sha256_hex};

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use grapt_session::{SessionHistoryStore, SessionToolCallPage};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::history_visibility::HistoryVisibility;
use grapt_store::session_event_queries::{scoped_rows, Scope, ScopedTerminal};
use grapt_store::write::EventStore;
use grapt_types::{
    ArtifactId, ArtifactRef, CaptureDisposition, EventSeq, PhysicalAttemptId, SessionId,
    ToolCallId, ToolExecution, ToolTerminalArtifact, ToolTerminalOutcome,
};

use crate::continuation::output_bounding::DOCUMENT_CAP_BYTES;
use crate::continuation::reused::{model_terminals, ReusedCalls};
use crate::continuation::rows::MAX_CONTINUATION_ROWS;
use crate::continuation::tool_history::{tool_identities, ToolIdentity};
use extract::{
    arg_u64, extract_canonical_path, extract_json_path, extract_json_sha256,
    extract_matching_file_sha256, extract_patch_edits, extract_read_lines_sha256,
    extract_read_sha256, is_truncated_read_output, read_args_json, read_bounded_text,
};

/// Durable annotation for a read whose recorded arguments no longer describe
/// the file or coordinates that ran. Such output cannot establish a receipt.
pub const REWRITTEN_READ_NOTE: &str =
    "A hook changed the read input. The original range was not verified.";

/// Maximum current-epoch read entries retained in [`WorkingState::observed_reads`].
pub const MAX_OBSERVED_READS: usize = 256;
/// Maximum prior-epoch/truncated read entries retained in [`WorkingState::prior_epoch_reads`].
pub const MAX_PRIOR_EPOCH_READS: usize = 256;
/// Maximum edited/written file entries retained in [`WorkingState::active_edits`].
pub const MAX_ACTIVE_EDITS: usize = 256;

const DEFAULT_READ_LIMIT: u64 = 400;
const DEFAULT_READ_LINES_COUNT: u64 = 400;

/// Exact line/column slice key for a `read` or `read_lines` observation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReadRangeKey {
    Read {
        offset: u64,
        limit: u64,
    },
    ReadLines {
        start_line: u64,
        start_column: u64,
        line_count: u64,
        structured: bool,
    },
}

impl ReadRangeKey {
    /// Accurate request description for duplicate-read pointer receipts.
    pub fn describe(&self) -> String {
        match *self {
            Self::Read { offset, limit } => {
                format!("same request: offset {offset}, limit {limit}")
            }
            Self::ReadLines {
                start_line,
                start_column,
                line_count,
                structured,
            } => match (start_column, structured) {
                (1, false) => {
                    format!("same request: start_line {start_line}, line_count {line_count}")
                }
                (1, true) => format!(
                    "same request: start_line {start_line}, line_count {line_count}, structured"
                ),
                (col, false) => format!(
                    "same request: start_line {start_line}, start_column {col}, line_count {line_count}"
                ),
                (col, true) => format!(
                    "same request: start_line {start_line}, start_column {col}, line_count {line_count}, structured"
                ),
            },
        }
    }
}

/// One completed full-content file read observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedRead {
    pub sha256: String,
    pub call_id: ToolCallId,
    pub artifact_id: Option<ArtifactId>,
    pub seq: u64,
    pub byte_len: u64,
}

/// Latest completed mutation (`edit`, `write`, `edit_notebook`, `patch`, `apply_patch`) on a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveEdit {
    pub sha256_after: String,
    pub call_id: ToolCallId,
    pub seq: u64,
}

/// Bounded, deterministic, out-of-prompt ledger of session working state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkingState {
    /// Durable sequence of the latest visible compaction or context-trimmed
    /// notice, if any. Reads at or before this sequence demote to
    /// `prior_epoch_reads`.
    pub context_reset_boundary: Option<u64>,
    /// Complete, untruncated reads observed in the active epoch.
    pub observed_reads: BTreeMap<(String, ReadRangeKey), ObservedRead>,
    /// Pre-compaction, pre-trim, or truncated reads. Consulted strictly for
    /// stale-file comparison, never for duplicate-read pointer suppression.
    pub prior_epoch_reads: BTreeMap<(String, ReadRangeKey), ObservedRead>,
    /// Latest successful file mutations keyed by canonical path.
    pub active_edits: BTreeMap<String, ActiveEdit>,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkingStateError {
    #[error("working-state visibility failed: {0}")]
    Visibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("working-state query failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("working-state context-reset sequence is negative")]
    NegativeResetSeq(#[source] std::num::TryFromIntError),
    #[error("working-state reused calls failed: {0}")]
    Reused(#[from] crate::continuation::reused::ReusedCallsError),
    #[error("working-state tool history failed: {0}")]
    History(#[from] grapt_session::HistoryReadError),
    #[error("working-state tool identities failed: {0}")]
    ToolRows(#[from] crate::continuation::tool_history::ToolRowsError),
    #[error("working-state nested query failed: {0}")]
    Query(#[from] grapt_store::session_event_queries::SessionQueryError),
}

struct CallMeta {
    tool: String,
    call_seq: u64,
    payload: Option<(ArtifactRef, CaptureDisposition)>,
}

struct SettledEvent {
    pin: Option<grapt_types::tool_lens::LensPin>,
    term_seq: u64,
    call_seq: u64,
    call_id: ToolCallId,
    tool: String,
    payload: Option<(ArtifactRef, CaptureDisposition)>,
    output: Option<ToolTerminalArtifact>,
    nested: bool,
}

struct ApplyContext<'a> {
    artifacts: &'a FilesystemArtifactStore,
    workspace_root: &'a Path,
    target_path: Option<&'a str>,
    in_current_epoch: bool,
}

impl WorkingState {
    /// Project all visible durable file-read and file-mutation events into a
    /// bounded [`WorkingState`].
    #[cfg(test)]
    pub fn project(
        store: &EventStore,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        workspace_root: &Path,
    ) -> Result<Self, WorkingStateError> {
        Self::project_for_path(store, artifacts, session, workspace_root, None)
    }

    /// Project visible durable file-read and file-mutation events scoped to
    /// `target_canonical_path` when supplied, skipping output artifact reads
    /// for unrelated paths and non-file tools.
    ///
    /// Performs strictly read-only queries (zero SQLite writes) and reconstructs
    /// identical state across process restarts. Respects [`HistoryVisibility`]
    /// rewinds and separates pre-compaction / pre-trim reads from the active
    /// epoch.
    pub fn project_for_path(
        store: &EventStore,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        workspace_root: &Path,
        target_canonical_path: Option<&str>,
    ) -> Result<Self, WorkingStateError> {
        let visible = HistoryVisibility::read(store.connection(), session)?.sql("seq");
        let visible_e = HistoryVisibility::read(store.connection(), session)?.sql("e.seq");
        let context_reset_boundary = latest_visible_context_reset_seq(store, session, &visible)?;
        let reused = ReusedCalls::read(store, session)?;
        let history = SessionHistoryStore::over(store);

        let Some((page, identities, terminals, window_from)) =
            load_projection_window(store, &history, session, context_reset_boundary, &reused)?
        else {
            return Ok(Self {
                context_reset_boundary,
                ..Self::default()
            });
        };

        let mut call_meta: HashMap<ToolCallId, CallMeta> = HashMap::new();
        for identity in identities {
            if identity.execution != ToolExecution::Local
                || !is_tracked_top_level_tool(identity.tool.as_str())
            {
                continue;
            }
            call_meta.insert(
                identity.call,
                CallMeta {
                    tool: identity.tool.as_str().to_owned(),
                    call_seq: identity.seq,
                    payload: None,
                },
            );
        }
        for row in page.rows() {
            let call = reused.label(row.call(), row.committed().seq);
            if let Some(meta) = call_meta.get_mut(&call) {
                meta.call_seq = row.committed().seq;
                meta.payload = Some((row.payload().clone(), row.disposition()));
            }
        }

        let projections = crate::continuation::tool_history::tool_projections(
            store,
            session,
            (window_from, None),
            MAX_CONTINUATION_ROWS,
        )?;
        let mut events: Vec<SettledEvent> = Vec::new();
        for row in terminals {
            let StoredTerminal::Readable(fact) = row.terminal else {
                continue;
            };
            let ToolTerminalOutcome::Completed { output } = fact.outcome() else {
                continue;
            };
            let Some(meta) = call_meta.get(fact.call()) else {
                continue;
            };
            events.push(SettledEvent {
                term_seq: row.seq,
                call_seq: meta.call_seq,
                call_id: fact.call().clone(),
                tool: meta.tool.clone(),
                payload: meta.payload.clone(),
                output: output.clone(),
                nested: false,
                pin: projections.get(fact.call()).map(|p| p.lens),
            });
        }

        if let Ok(nested) = load_nested_mutations(store, session, window_from, &visible_e) {
            events.extend(nested);
        }
        events.sort_by_key(|event| event.term_seq);

        let mut state = Self {
            context_reset_boundary,
            ..Self::default()
        };
        for event in &events {
            let in_current_epoch = !event.nested
                && context_reset_boundary
                    .is_none_or(|boundary| event.call_seq > boundary && event.term_seq > boundary);
            let ctx = ApplyContext {
                artifacts,
                workspace_root,
                target_path: target_canonical_path,
                in_current_epoch,
            };
            state.apply_event(&ctx, event);
        }
        Ok(state)
    }

    /// Look up a complete, untruncated read from the **current active epoch**
    /// only. Never consults `prior_epoch_reads`.
    pub fn lookup_current_read(
        &self,
        canonical_path: &str,
        range: &ReadRangeKey,
    ) -> Option<&ObservedRead> {
        self.observed_reads
            .get(&(canonical_path.to_owned(), range.clone()))
    }

    /// Latest recorded SHA-256 and originating call for `canonical_path` across
    /// current-epoch reads, prior-epoch reads, and active edits.
    pub fn latest_known_version<'a>(
        &'a self,
        canonical_path: &str,
    ) -> Option<(&'a str, &'a ToolCallId, u64)> {
        let mut latest: Option<(&'a str, &'a ToolCallId, u64)> = None;
        for ((path, _), obs) in self
            .prior_epoch_reads
            .iter()
            .chain(self.observed_reads.iter())
        {
            if path == canonical_path && latest.is_none_or(|(_, _, prev_seq)| obs.seq >= prev_seq) {
                latest = Some((obs.sha256.as_str(), &obs.call_id, obs.seq));
            }
        }
        if let Some(edit) = self.active_edits.get(canonical_path) {
            if latest.is_none_or(|(_, _, prev_seq)| edit.seq >= prev_seq) {
                latest = Some((edit.sha256_after.as_str(), &edit.call_id, edit.seq));
            }
        }
        latest
    }

    fn apply_event(&mut self, ctx: &ApplyContext<'_>, event: &SettledEvent) {
        match event.tool.as_str() {
            "read" | "read_lines" if !event.nested => self.apply_completed_read(ctx, event),
            "edit" | "write" | "edit_notebook" => self.apply_completed_single_edit(ctx, event),
            "patch" | "apply_patch" => self.apply_completed_patch(ctx, event),
            _ => {}
        }
    }

    fn apply_completed_read(&mut self, ctx: &ApplyContext<'_>, event: &SettledEvent) {
        let args = read_args_json(ctx.artifacts, event);
        let Some(path) = args
            .as_ref()
            .and_then(|v| extract_canonical_path(v, ctx.workspace_root))
        else {
            return;
        };
        if ctx.target_path.is_some_and(|want| want != path) {
            return;
        }
        let Some(artifact) = event.output.as_ref() else {
            return;
        };
        let Some(text) =
            read_bounded_text(ctx.artifacts, artifact.reference(), artifact.disposition())
        else {
            return;
        };
        if extract::read_was_rewritten(&text) {
            return;
        }
        let (sha256, range, eligible_for_pointer) = if event.tool == "read" {
            let Some(sha256) = extract_read_sha256(&text) else {
                return;
            };
            let range = ReadRangeKey::Read {
                offset: args
                    .as_ref()
                    .and_then(|v| arg_u64(v, "offset"))
                    .unwrap_or(1),
                limit: args
                    .as_ref()
                    .and_then(|v| arg_u64(v, "limit"))
                    .unwrap_or(DEFAULT_READ_LIMIT),
            };
            let eligible = ctx.in_current_epoch && !is_truncated_read_output(&text);
            (sha256, range, eligible)
        } else {
            let Some(sha256) = extract_read_lines_sha256(&text) else {
                return;
            };
            let range = ReadRangeKey::ReadLines {
                start_line: args
                    .as_ref()
                    .and_then(|v| arg_u64(v, "start_line"))
                    .unwrap_or(1),
                start_column: args
                    .as_ref()
                    .and_then(|v| arg_u64(v, "start_column"))
                    .unwrap_or(1),
                line_count: args
                    .as_ref()
                    .and_then(|v| arg_u64(v, "line_count"))
                    .unwrap_or(DEFAULT_READ_LINES_COUNT),
                structured: args
                    .as_ref()
                    .and_then(|v| v.get("structured").and_then(serde_json::Value::as_bool))
                    .unwrap_or(false),
            };
            let eligible =
                ctx.in_current_epoch && artifact.reference().length() <= DOCUMENT_CAP_BYTES as u64;
            (sha256, range, eligible)
        };
        let observed = ObservedRead {
            sha256,
            call_id: event.call_id.clone(),
            artifact_id: Some(artifact.reference().id().clone()),
            seq: event.term_seq,
            byte_len: artifact.reference().length(),
        };
        self.record_read((path, range), observed, eligible_for_pointer);
    }

    fn apply_completed_single_edit(&mut self, ctx: &ApplyContext<'_>, event: &SettledEvent) {
        // For `write`, inspect the small output JSON first so large `content`
        // argument artifacts for unrelated files are never opened.
        let mut output_text = None;
        let mut args_cache = None;
        let path = if event.tool == "write" {
            output_text = event.output.as_ref().and_then(|artifact| {
                read_bounded_text(ctx.artifacts, artifact.reference(), artifact.disposition())
            });
            output_text
                .as_deref()
                .and_then(|text| extract_json_path(text, ctx.workspace_root))
                .or_else(|| {
                    args_cache = read_args_json(ctx.artifacts, event);
                    args_cache
                        .as_ref()
                        .and_then(|v| extract_canonical_path(v, ctx.workspace_root))
                })
        } else {
            args_cache = read_args_json(ctx.artifacts, event);
            args_cache
                .as_ref()
                .and_then(|v| extract_canonical_path(v, ctx.workspace_root))
        };
        let Some(path) = path else {
            return;
        };
        if ctx.target_path.is_some_and(|want| want != path) {
            return;
        }
        if output_text.is_none() {
            output_text = event.output.as_ref().and_then(|artifact| {
                read_bounded_text(ctx.artifacts, artifact.reference(), artifact.disposition())
            });
        }
        let from_files = output_text
            .as_deref()
            .and_then(|text| extract_matching_file_sha256(text, &path, ctx.workspace_root));
        let from_top = output_text.as_deref().and_then(extract_json_sha256);
        let sha256_after = from_files.or(from_top).or_else(|| {
            if event.tool != "write" {
                return None;
            }
            if args_cache.is_none() {
                args_cache = read_args_json(ctx.artifacts, event);
            }
            args_cache
                .as_ref()
                .and_then(|v| v.get("content").and_then(serde_json::Value::as_str))
                .map(|content| sha256_hex(content.as_bytes()))
        });
        if let Some(sha256_after) = sha256_after {
            self.record_edit(
                path,
                ActiveEdit {
                    sha256_after,
                    call_id: event.call_id.clone(),
                    seq: event.term_seq,
                },
            );
        }
    }

    fn apply_completed_patch(&mut self, ctx: &ApplyContext<'_>, event: &SettledEvent) {
        let Some(artifact) = event.output.as_ref() else {
            return;
        };
        let Some(text) =
            read_bounded_text(ctx.artifacts, artifact.reference(), artifact.disposition())
        else {
            return;
        };
        for (path, sha256_after) in extract_patch_edits(&text, ctx.workspace_root) {
            if ctx.target_path.is_some_and(|want| want != path) {
                continue;
            }
            self.record_edit(
                path,
                ActiveEdit {
                    sha256_after,
                    call_id: event.call_id.clone(),
                    seq: event.term_seq,
                },
            );
        }
    }

    fn record_read(
        &mut self,
        key: (String, ReadRangeKey),
        observed: ObservedRead,
        in_current_epoch: bool,
    ) {
        let (map, limit) = if in_current_epoch {
            (&mut self.observed_reads, MAX_OBSERVED_READS)
        } else {
            (&mut self.prior_epoch_reads, MAX_PRIOR_EPOCH_READS)
        };
        map.insert(key, observed);
        while map.len() > limit {
            let Some(oldest) = map
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            map.remove(&oldest);
        }
    }

    fn record_edit(&mut self, path: String, edit: ActiveEdit) {
        self.active_edits.insert(path, edit);
        while self.active_edits.len() > MAX_ACTIVE_EDITS {
            let Some(oldest) = self
                .active_edits
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.active_edits.remove(&oldest);
        }
    }
}

fn is_tracked_top_level_tool(tool: &str) -> bool {
    matches!(
        tool,
        "read" | "read_lines" | "edit" | "write" | "edit_notebook" | "patch" | "apply_patch"
    )
}

fn is_nested_mutation_tool(tool: &str) -> bool {
    matches!(
        tool,
        "edit" | "write" | "edit_notebook" | "patch" | "apply_patch"
    )
}

fn latest_visible_context_reset_seq(
    store: &EventStore,
    session: &SessionId,
    visible_sql: &str,
) -> Result<Option<u64>, WorkingStateError> {
    let sql = format!(
        "SELECT MAX(seq) FROM event
         WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND {visible_sql}
           AND (
               type LIKE 'session.compaction.ended.%'
               OR (
                   type = 'session.notice.recorded.1'
                   AND json_valid(data) = 1
                   AND json_extract(data, '$.kind') = 'context-trimmed'
               )
           )"
    );
    let raw: Option<i64> = store
        .connection()
        .query_row(&sql, [session.as_str()], |row| row.get(0))?;
    raw.map(u64::try_from)
        .transpose()
        .map_err(WorkingStateError::NegativeResetSeq)
}

type ProjectionWindow = (
    SessionToolCallPage,
    Vec<ToolIdentity>,
    Vec<ScopedTerminal>,
    Option<EventSeq>,
);

fn load_projection_window(
    store: &EventStore,
    history: &SessionHistoryStore<'_>,
    session: &SessionId,
    context_reset_boundary: Option<u64>,
    reused: &ReusedCalls,
) -> Result<Option<ProjectionWindow>, WorkingStateError> {
    match load_window_from(store, history, session, None, reused) {
        Ok((page, identities, terminals)) => Ok(Some((page, identities, terminals, None))),
        Err(error) if is_row_bound_error(&error) => {
            let Some(boundary) = context_reset_boundary else {
                return Ok(None);
            };
            let from = Some(EventSeq::new(boundary));
            match load_window_from(store, history, session, from, reused) {
                Ok((page, identities, terminals)) => Ok(Some((page, identities, terminals, from))),
                Err(fallback_error) if is_row_bound_error(&fallback_error) => Ok(None),
                Err(fallback_error) => Err(fallback_error),
            }
        }
        Err(error) => Err(error),
    }
}

fn load_window_from(
    store: &EventStore,
    history: &SessionHistoryStore<'_>,
    session: &SessionId,
    from: Option<EventSeq>,
    reused: &ReusedCalls,
) -> Result<(SessionToolCallPage, Vec<ToolIdentity>, Vec<ScopedTerminal>), WorkingStateError> {
    let page = match from {
        Some(seq) => history.tool_call_page_from(session, seq)?,
        None => history.tool_call_page(session)?,
    };
    let identities = tool_identities(
        store,
        session,
        (from, None),
        None,
        MAX_CONTINUATION_ROWS,
        reused,
    )?;
    let terminals = model_terminals(store, session, (from, None), None, MAX_CONTINUATION_ROWS)?;
    Ok((page, identities, terminals))
}

fn load_nested_mutations(
    store: &EventStore,
    session: &SessionId,
    from: Option<EventSeq>,
    visible_e: &str,
) -> Result<Vec<SettledEvent>, WorkingStateError> {
    let starts = scoped_rows(
        store,
        session,
        "session.tool.nested.started.1",
        from,
        None,
        Scope::Call(None, "$.call"),
        MAX_CONTINUATION_ROWS,
    )?;
    let mut mutations: HashMap<(PhysicalAttemptId, ToolCallId), CallMeta> = HashMap::new();
    for (seq, raw) in starts {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Ok(fact) = grapt_store::event::session_tool_nested::decode(&value) else {
            continue;
        };
        if !is_nested_mutation_tool(fact.tool().as_str()) {
            continue;
        }
        mutations.insert(
            (fact.attempt().clone(), fact.call().clone()),
            CallMeta {
                tool: fact.tool().as_str().to_owned(),
                call_seq: seq,
                payload: Some((fact.input().reference().clone(), fact.input().disposition())),
            },
        );
    }
    if mutations.is_empty() {
        return Ok(Vec::new());
    }
    let from_sql = from.map_or(i64::MIN, |seq| {
        i64::try_from(seq.value()).unwrap_or(i64::MAX)
    });
    let bounded = grapt_store::stored_terminal::bounded_column("e.data");
    let limit = i64::try_from(MAX_CONTINUATION_ROWS).unwrap_or(i64::MAX);
    let sql = format!(
        "SELECT e.seq, {bounded} FROM event e
         WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1
           AND {visible_e}
           AND e.type = 'session.tool.terminal.1'
           AND (e.seq >= ?2 OR e.seq < 0)
           AND json_valid(e.data) = 1
           AND (json_extract(e.data, '$.attempt'), json_extract(e.data, '$.call')) IN (
               SELECT json_extract(n.data, '$.attempt'), json_extract(n.data, '$.call')
               FROM event n
               WHERE n.aggregate_family = 'session' AND n.aggregate_id = ?1
                 AND n.type = 'session.tool.nested.started.1'
                 AND json_valid(n.data) = 1
                 AND json_extract(n.data, '$.tool') IN ('edit', 'write', 'edit_notebook', 'patch', 'apply_patch')
           )
         ORDER BY e.seq ASC LIMIT ?3"
    );
    let mut statement = store.connection().prepare(&sql)?;
    let rows = statement.query_map((session.as_str(), from_sql, limit), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            grapt_store::stored_terminal::classify(row, 1)?,
        ))
    })?;
    let mut settled = Vec::new();
    for row in rows {
        let (seq_raw, terminal) = row?;
        let Ok(term_seq) = u64::try_from(seq_raw) else {
            continue;
        };
        let StoredTerminal::Readable(fact) = terminal else {
            continue;
        };
        let ToolTerminalOutcome::Completed { output } = fact.outcome() else {
            continue;
        };
        let Some(meta) = mutations.get(&(fact.attempt().clone(), fact.call().clone())) else {
            continue;
        };
        settled.push(SettledEvent {
            term_seq,
            call_seq: meta.call_seq,
            call_id: fact.call().clone(),
            tool: meta.tool.clone(),
            payload: meta.payload.clone(),
            output: output.clone(),
            nested: true,
            pin: None,
        });
    }
    Ok(settled)
}

fn is_row_bound_error(error: &WorkingStateError) -> bool {
    use crate::continuation::reused::ReusedCallsError;
    use crate::continuation::tool_history::ToolRowsError;
    use grapt_session::HistoryReadError;
    use grapt_store::session_event_queries::SessionQueryError;
    matches!(
        error,
        WorkingStateError::History(
            HistoryReadError::ToolCallPageTooLong { .. } | HistoryReadError::WindowTooLong { .. }
        ) | WorkingStateError::ToolRows(
            ToolRowsError::IdentityRowBound
                | ToolRowsError::QueryFailed(SessionQueryError::RowBound { .. })
        ) | WorkingStateError::Reused(ReusedCallsError::QueryFailed(
            SessionQueryError::RowBound { .. }
        )) | WorkingStateError::Query(SessionQueryError::RowBound { .. })
    )
}

#[cfg(test)]
mod tests;
