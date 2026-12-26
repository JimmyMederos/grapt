//! Out-of-prompt deterministic working-state ledger projected read-only from
//! visible durable session events.
//!
//! Never injected into system prompts or request prefixes. Tracks:
//! - `observed_reads`: file reads in the active uncompacted epoch (eligible for
//!   duplicate-read pointer receipts while unchanged on disk);
//! - `prior_epoch_reads`: pre-compaction file reads (used strictly for
//!   stale-file comparison, never for duplicate-read suppression);
//! - `active_edits`: latest post-edit SHA-256 digests per canonical file path;
//! - `candidate_files`: bounded set of recently touched/searched paths;
//! - `unresolved_failures`: bounded list of failed calls not yet superseded by
//!   a later passing call.

mod extract;
pub use extract::{canonical_path_key, sha256_hex};

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use grapt_session::{SessionHistoryStore, SessionToolCallPage};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::history_visibility::HistoryVisibility;
use grapt_store::session_event_queries::ScopedTerminal;
use grapt_store::write::EventStore;
use grapt_types::{
    ArtifactId, ArtifactRef, CaptureDisposition, EventSeq, SessionId, ToolCallId, ToolExecution,
    ToolTerminalOutcome,
};

use crate::continuation::reused::{model_terminals, ReusedCalls};
use crate::continuation::rows::MAX_CONTINUATION_ROWS;
use crate::continuation::tool_history::{tool_identities, ToolIdentity};
use extract::{
    arg_u64, extract_canonical_path, extract_json_sha256, extract_patch_edits,
    extract_read_lines_sha256, extract_read_sha256, extract_target, is_path_tool,
    probe_shell_nonzero_exit, read_args_json, read_bounded_text, terminal_artifact_id,
};

/// Maximum current-epoch read entries retained in [`WorkingState::observed_reads`].
pub const MAX_OBSERVED_READS: usize = 256;
/// Maximum pre-compaction read entries retained in [`WorkingState::prior_epoch_reads`].
pub const MAX_PRIOR_EPOCH_READS: usize = 256;
/// Maximum edited/written file entries retained in [`WorkingState::active_edits`].
pub const MAX_ACTIVE_EDITS: usize = 256;
/// Maximum recently touched/searched paths retained in [`WorkingState::candidate_files`].
pub const MAX_CANDIDATE_FILES: usize = 256;
/// Maximum unresolved failed calls retained in [`WorkingState::unresolved_failures`].
pub const MAX_UNRESOLVED_FAILURES: usize = 64;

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
    /// Compact human-readable range description for pointer receipts.
    pub fn describe(&self) -> String {
        match *self {
            Self::Read { offset, limit } => {
                let end = offset.saturating_add(limit.saturating_sub(1));
                format!("lines {offset}..={end}")
            }
            Self::ReadLines {
                start_line,
                start_column,
                line_count,
                structured,
            } => {
                let end = start_line.saturating_add(line_count.saturating_sub(1));
                match (start_column, structured) {
                    (1, false) => format!("lines {start_line}..={end}"),
                    (1, true) => format!("lines {start_line}..={end}, structured"),
                    (col, false) => format!("lines {start_line}..={end}, col {col}"),
                    (col, true) => format!("lines {start_line}..={end}, col {col}, structured"),
                }
            }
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

/// Latest completed mutation (`edit`, `write`, `patch`, `apply_patch`) on a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveEdit {
    pub sha256_after: String,
    pub call_id: ToolCallId,
    pub seq: u64,
}

/// A failed tool or non-zero shell call not yet superseded by a passing call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedFailure {
    pub tool: String,
    pub target: Option<String>,
    pub call_id: ToolCallId,
    pub artifact_id: Option<ArtifactId>,
    pub seq: u64,
}

/// Bounded, deterministic, out-of-prompt ledger of session working state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkingState {
    /// Durable sequence of the latest visible committed compaction, if any.
    pub compaction_boundary: Option<u64>,
    /// Full-content reads observed in the current active uncompacted epoch.
    pub observed_reads: BTreeMap<(String, ReadRangeKey), ObservedRead>,
    /// Full-content reads observed before the latest committed compaction.
    /// Consulted only for stale-file comparison, never for pointer suppression.
    pub prior_epoch_reads: BTreeMap<(String, ReadRangeKey), ObservedRead>,
    /// Latest successful file mutations keyed by canonical path.
    pub active_edits: BTreeMap<String, ActiveEdit>,
    /// Recently touched/searched canonical paths mapped to latest visible seq.
    pub candidate_files: BTreeMap<String, u64>,
    /// Failed tool/shell calls not yet superseded by a later passing call.
    pub unresolved_failures: Vec<UnresolvedFailure>,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkingStateError {
    #[error("working-state visibility failed: {0}")]
    Visibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("working-state query failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("working-state compaction sequence is negative")]
    NegativeCompactionSeq(#[source] std::num::TryFromIntError),
    #[error("working-state reused calls failed: {0}")]
    Reused(#[from] crate::continuation::reused::ReusedCallsError),
    #[error("working-state tool history failed: {0}")]
    History(#[from] grapt_session::HistoryReadError),
    #[error("working-state tool identities failed: {0}")]
    ToolRows(#[from] crate::continuation::tool_history::ToolRowsError),
}

struct CallMeta {
    tool: String,
    call_seq: u64,
    payload: Option<(ArtifactRef, CaptureDisposition)>,
}

struct TerminalContext<'a> {
    artifacts: &'a FilesystemArtifactStore,
    workspace_root: &'a Path,
    meta: &'a CallMeta,
    call_id: &'a ToolCallId,
    outcome: &'a ToolTerminalOutcome,
    term_seq: u64,
    in_current_epoch: bool,
}

impl WorkingState {
    /// Project the visible durable event log into a bounded [`WorkingState`].
    ///
    /// Performs strictly read-only queries (zero SQLite writes) and reconstructs
    /// identical state across process restarts. Respects [`HistoryVisibility`]
    /// rewinds and separates pre-compaction reads from the active epoch.
    pub fn project(
        store: &EventStore,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        workspace_root: &Path,
    ) -> Result<Self, WorkingStateError> {
        let visible = HistoryVisibility::read(store.connection(), session)?.sql("seq");
        let compaction_boundary = latest_visible_compaction_seq(store, session, &visible)?;
        let reused = ReusedCalls::read(store, session)?;
        let history = SessionHistoryStore::over(store);

        let Some((page, identities, terminals)) =
            load_projection_window(store, &history, session, compaction_boundary, &reused)?
        else {
            return Ok(Self {
                compaction_boundary,
                ..Self::default()
            });
        };

        let mut call_meta: HashMap<ToolCallId, CallMeta> = HashMap::new();
        for identity in identities {
            if identity.execution != ToolExecution::Local {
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

        let mut state = Self {
            compaction_boundary,
            ..Self::default()
        };
        for row in terminals {
            let StoredTerminal::Readable(fact) = row.terminal else {
                continue;
            };
            let Some(meta) = call_meta.get(fact.call()) else {
                continue;
            };
            let in_current_epoch = compaction_boundary
                .is_none_or(|boundary| meta.call_seq > boundary && row.seq > boundary);
            state.apply_terminal(TerminalContext {
                artifacts,
                workspace_root,
                meta,
                call_id: fact.call(),
                outcome: fact.outcome(),
                term_seq: row.seq,
                in_current_epoch,
            });
        }
        Ok(state)
    }

    /// Look up a full-content read from the **current active uncompacted epoch**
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

    fn apply_terminal(&mut self, ctx: TerminalContext<'_>) {
        let tool = ctx.meta.tool.as_str();
        let args = read_args_json(ctx.artifacts, ctx.meta.payload.as_ref());
        let target = extract_target(tool, args.as_ref(), ctx.workspace_root);
        let artifact_id = terminal_artifact_id(ctx.outcome).cloned();

        match ctx.outcome {
            ToolTerminalOutcome::Failed { .. }
            | ToolTerminalOutcome::Cancelled { .. }
            | ToolTerminalOutcome::ResultMissing => {
                if is_path_tool(tool) {
                    if let Some(path) = target.as_deref() {
                        self.record_candidate(path, ctx.term_seq);
                    }
                }
                self.record_failure(UnresolvedFailure {
                    tool: tool.to_owned(),
                    target,
                    call_id: ctx.call_id.clone(),
                    artifact_id,
                    seq: ctx.term_seq,
                });
            }
            ToolTerminalOutcome::Completed { output } => {
                if matches!(tool, "shell" | "exec_command") {
                    if let Some(artifact) = output.as_ref() {
                        if probe_shell_nonzero_exit(
                            ctx.artifacts,
                            artifact.reference(),
                            artifact.disposition(),
                        ) == Some(true)
                        {
                            self.record_failure(UnresolvedFailure {
                                tool: tool.to_owned(),
                                target,
                                call_id: ctx.call_id.clone(),
                                artifact_id,
                                seq: ctx.term_seq,
                            });
                            return;
                        }
                    }
                }
                self.resolve_failures(tool, target.as_deref());
                self.apply_completed(&ctx, args.as_ref(), output.as_ref());
            }
        }
    }

    fn apply_completed(
        &mut self,
        ctx: &TerminalContext<'_>,
        args: Option<&serde_json::Value>,
        output: Option<&grapt_types::ToolTerminalArtifact>,
    ) {
        let tool = ctx.meta.tool.as_str();
        match tool {
            "read" | "read_lines" => self.apply_completed_read(ctx, tool, args, output),
            "edit" | "write" => self.apply_completed_single_edit(ctx, tool, args, output),
            "patch" | "apply_patch" => {
                let Some(artifact) = output else {
                    return;
                };
                let Some(text) =
                    read_bounded_text(ctx.artifacts, artifact.reference(), artifact.disposition())
                else {
                    return;
                };
                for (path, sha256_after) in extract_patch_edits(&text, ctx.workspace_root) {
                    self.record_candidate(&path, ctx.term_seq);
                    self.record_edit(
                        path,
                        ActiveEdit {
                            sha256_after,
                            call_id: ctx.call_id.clone(),
                            seq: ctx.term_seq,
                        },
                    );
                }
            }
            "grep" | "glob" | "list" => {
                if let Some(path) = args.and_then(|v| extract_canonical_path(v, ctx.workspace_root))
                {
                    self.record_candidate(&path, ctx.term_seq);
                }
            }
            _ => {}
        }
    }

    fn apply_completed_read(
        &mut self,
        ctx: &TerminalContext<'_>,
        tool: &str,
        args: Option<&serde_json::Value>,
        output: Option<&grapt_types::ToolTerminalArtifact>,
    ) {
        let Some(path) = args.and_then(|v| extract_canonical_path(v, ctx.workspace_root)) else {
            return;
        };
        self.record_candidate(&path, ctx.term_seq);
        let Some(artifact) = output else {
            return;
        };
        let Some(text) =
            read_bounded_text(ctx.artifacts, artifact.reference(), artifact.disposition())
        else {
            return;
        };
        let (sha256, range) = if tool == "read" {
            let Some(sha256) = extract_read_sha256(&text) else {
                return;
            };
            let range = ReadRangeKey::Read {
                offset: args.and_then(|v| arg_u64(v, "offset")).unwrap_or(1),
                limit: args
                    .and_then(|v| arg_u64(v, "limit"))
                    .unwrap_or(DEFAULT_READ_LIMIT),
            };
            (sha256, range)
        } else {
            let Some(sha256) = extract_read_lines_sha256(&text) else {
                return;
            };
            let range = ReadRangeKey::ReadLines {
                start_line: args.and_then(|v| arg_u64(v, "start_line")).unwrap_or(1),
                start_column: args.and_then(|v| arg_u64(v, "start_column")).unwrap_or(1),
                line_count: args
                    .and_then(|v| arg_u64(v, "line_count"))
                    .unwrap_or(DEFAULT_READ_LINES_COUNT),
                structured: args
                    .and_then(|v| v.get("structured").and_then(serde_json::Value::as_bool))
                    .unwrap_or(false),
            };
            (sha256, range)
        };
        let observed = ObservedRead {
            sha256,
            call_id: ctx.call_id.clone(),
            artifact_id: Some(artifact.reference().id().clone()),
            seq: ctx.term_seq,
            byte_len: artifact.reference().length(),
        };
        self.record_read((path, range), observed, ctx.in_current_epoch);
    }

    fn apply_completed_single_edit(
        &mut self,
        ctx: &TerminalContext<'_>,
        tool: &str,
        args: Option<&serde_json::Value>,
        output: Option<&grapt_types::ToolTerminalArtifact>,
    ) {
        let Some(path) = args.and_then(|v| extract_canonical_path(v, ctx.workspace_root)) else {
            return;
        };
        self.record_candidate(&path, ctx.term_seq);
        let from_output = output
            .and_then(|artifact| {
                read_bounded_text(ctx.artifacts, artifact.reference(), artifact.disposition())
            })
            .and_then(|text| extract_json_sha256(&text));
        let sha256_after = from_output.or_else(|| {
            (tool == "write")
                .then(|| {
                    args.and_then(|v| v.get("content").and_then(serde_json::Value::as_str))
                        .map(|content| sha256_hex(content.as_bytes()))
                })
                .flatten()
        });
        if let Some(sha256_after) = sha256_after {
            self.record_edit(
                path,
                ActiveEdit {
                    sha256_after,
                    call_id: ctx.call_id.clone(),
                    seq: ctx.term_seq,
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

    fn record_candidate(&mut self, path: &str, seq: u64) {
        self.candidate_files.insert(path.to_owned(), seq);
        while self.candidate_files.len() > MAX_CANDIDATE_FILES {
            let Some(oldest) = self
                .candidate_files
                .iter()
                .min_by_key(|(_, entry_seq)| **entry_seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.candidate_files.remove(&oldest);
        }
    }

    fn record_failure(&mut self, failure: UnresolvedFailure) {
        self.unresolved_failures.push(failure);
        if self.unresolved_failures.len() > MAX_UNRESOLVED_FAILURES {
            let overflow = self.unresolved_failures.len() - MAX_UNRESOLVED_FAILURES;
            self.unresolved_failures.drain(..overflow);
        }
    }

    fn resolve_failures(&mut self, tool: &str, target: Option<&str>) {
        self.unresolved_failures.retain(|entry| {
            if entry.tool != tool {
                return true;
            }
            match (entry.target.as_deref(), target) {
                (Some(prev), Some(curr)) => prev != curr,
                (None, None) => false,
                _ => true,
            }
        });
    }
}

fn latest_visible_compaction_seq(
    store: &EventStore,
    session: &SessionId,
    visible_sql: &str,
) -> Result<Option<u64>, WorkingStateError> {
    let sql = format!(
        "SELECT MAX(seq) FROM event
         WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND {visible_sql}
           AND type LIKE 'session.compaction.ended.%'"
    );
    let raw: Option<i64> = store
        .connection()
        .query_row(&sql, [session.as_str()], |row| row.get(0))?;
    raw.map(u64::try_from)
        .transpose()
        .map_err(WorkingStateError::NegativeCompactionSeq)
}

type ProjectionWindow = (SessionToolCallPage, Vec<ToolIdentity>, Vec<ScopedTerminal>);

fn load_projection_window(
    store: &EventStore,
    history: &SessionHistoryStore<'_>,
    session: &SessionId,
    compaction_boundary: Option<u64>,
    reused: &ReusedCalls,
) -> Result<Option<ProjectionWindow>, WorkingStateError> {
    match load_window_from(store, history, session, None, reused) {
        Ok(window) => Ok(Some(window)),
        Err(error) if is_row_bound_error(&error) => {
            let Some(boundary) = compaction_boundary else {
                return Ok(None);
            };
            let from = Some(EventSeq::new(boundary));
            match load_window_from(store, history, session, from, reused) {
                Ok(window) => Ok(Some(window)),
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
) -> Result<ProjectionWindow, WorkingStateError> {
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
        ))
    )
}

#[cfg(test)]
mod tests;
