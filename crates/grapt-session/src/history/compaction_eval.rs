//! Bounded, strictly read-only 5-call and 10-call post-compaction recovery
//! projection over committed compaction boundaries, coding attempts, and
//! settled tool calls. Never exports raw paths, prompts, or tool arguments.

use std::collections::{BTreeMap, HashMap, HashSet};

use grapt_store::artifact::{ArtifactStore, FilesystemArtifactStore, ReadBudget};
use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::event::{
    compaction_call, session_compaction, session_message, session_step_failed,
    session_step_observed, session_tool_identity, session_tool_projection,
};
use grapt_store::read_snapshot::ReadSnapshot;
use grapt_types::request_cache::RequestHash;
use grapt_types::{
    CompactionTrigger, ContentKind, ContextFailure, ParentSeq, PhysicalAttemptId, SessionId,
    StepTerminalReason, ToolCallId, ToolTerminalOutcome,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::history::accounting::{AccountingError, UnreadableColumn};
use crate::history::accounting_model::{
    AccountingSnapshot, MAX_ACCOUNTING_BYTES, MAX_ACCOUNTING_ROWS, ROW_BYTES,
};
use crate::history::store::SessionHistoryStore;

mod window;
use window::build_eval;

const EVAL_PAGE_ROWS: usize = 4096;

const EVAL_FIRST_PAGE_SQL: &str = "SELECT seq, created,
    CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
    CASE WHEN length(CAST(data AS BLOB)) <= ?4 THEN data END
 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
 AND (?5 IS NULL OR seq <= ?5)
 AND type IN (
    'session.compaction.started.1', 'session.compaction.ended.1',
    'session.compaction.ended.2', 'session.compaction.failed.1',
    'session.compaction.call.started.1', 'session.compaction.call.ended.1',
    'session.step.failed.2', 'session.step.failed.3',
    'session.tool.input.started.1', 'session.tool.input.started.2',
    'session.tool.call.projected.1', 'session.tool.terminal.1',
    'session.tool.called.1', 'session.content.appended.1'
 )
 ORDER BY seq LIMIT ?3";

const EVAL_NEXT_PAGE_SQL: &str = "SELECT seq, created,
    CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
    CASE WHEN length(CAST(data AS BLOB)) <= ?4 THEN data END
 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
 AND seq > ?2 AND (?5 IS NULL OR seq <= ?5)
 AND type IN (
    'session.compaction.started.1', 'session.compaction.ended.1',
    'session.compaction.ended.2', 'session.compaction.failed.1',
    'session.compaction.call.started.1', 'session.compaction.call.ended.1',
    'session.step.failed.2', 'session.step.failed.3',
    'session.tool.input.started.1', 'session.tool.input.started.2',
    'session.tool.call.projected.1', 'session.tool.terminal.1',
    'session.tool.called.1', 'session.content.appended.1'
 )
 ORDER BY seq LIMIT ?3";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CompactionRecoveryWindow {
    pub window_calls: u32,
    pub observed_calls: u32,
    pub fresh_input_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_share: Option<f64>,
    pub unchanged_reread_count: u32,
    pub repeated_search_count: u32,
    pub shell_tool_calls: u32,
    pub reread_scope: &'static str,
    pub calls_to_next_substantive_action: Option<u32>,
    pub wall_ms_to_next_substantive_action: Option<i64>,
    pub calls_to_next_compaction: Option<u32>,
    pub early_completion: Option<bool>,
    pub missing_usage_attempts: u32,
    pub missing_fingerprint_attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CompactionBoundaryEval {
    pub seq: u64,
    pub committed_ms: i64,
    pub compaction_id: Option<String>,
    pub trigger: Option<String>,
    pub window_5: CompactionRecoveryWindow,
    pub window_10: CompactionRecoveryWindow,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CompactionLifecycleCounts {
    pub started: u64,
    pub succeeded: u64,
    pub fallback_used: u64,
    pub failed: u64,
    pub unfittable: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CompactionEvalSnapshot {
    pub boundaries: Vec<CompactionBoundaryEval>,
    pub lifecycle: CompactionLifecycleCounts,
    pub rows_read: usize,
    pub bytes_read: usize,
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolActionClass {
    Read,
    Search,
    Substantive,
    Other,
}

pub(super) struct CompactionBoundary {
    pub(super) seq: u64,
    pub(super) committed_ms: i64,
    pub(super) compaction_id: Option<String>,
    pub(super) trigger: Option<String>,
}

pub(super) struct SettledToolCall {
    pub(super) seq: u64,
    pub(super) created_ms: i64,
    pub(super) attempt: Option<PhysicalAttemptId>,
    pub(super) class: ToolActionClass,
    pub(super) is_shell: bool,
    pub(super) completed: bool,
    pub(super) target_digest: Option<RequestHash>,
    pub(super) output_digest: Option<String>,
}

/// Canonicalize wire or legacy tool names before classification and hashing.
pub fn normalize_canonical_tool(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "read" | "read_file" | "read_lines" => "read".to_owned(),
        "view_image" => "view_image".to_owned(),
        "read_notebook" => "read_notebook".to_owned(),
        "grep" | "ripgrep" | "search" => "grep".to_owned(),
        "glob" | "find" => "glob".to_owned(),
        "list" | "ls" => "list".to_owned(),
        "web_search" | "websearch" => "web_search".to_owned(),
        "edit" | "edit_file" | "replace" | "str_replace" | "multiedit" => "edit".to_owned(),
        "write" | "write_file" => "write".to_owned(),
        "patch" | "apply_patch" => "apply_patch".to_owned(),
        "edit_notebook" | "notebookedit" => "edit_notebook".to_owned(),
        "bash" | "shell" | "exec_command" | "write_stdin" | "run_command" => "bash".to_owned(),
        other => other.to_owned(),
    }
}

fn classify_tool_action(canonical: &str) -> ToolActionClass {
    match canonical {
        "read" | "view_image" | "read_notebook" => ToolActionClass::Read,
        "grep" | "glob" | "list" | "web_search" => ToolActionClass::Search,
        "edit" | "write" | "apply_patch" | "edit_notebook" | "bash" => ToolActionClass::Substantive,
        "todoread" | "todowrite" | "history_output" | "unknown" | "" => ToolActionClass::Other,
        _ => ToolActionClass::Substantive,
    }
}

/// Hash a tool call's normalized `(path, range)` or search-query coordinates
/// into a 32-byte digest. Raw paths and prompts never leave this function.
pub fn hash_tool_target(canonical_tool: &str, args: &Value) -> RequestHash {
    let mut hasher = Sha256::new();
    hasher.update(b"grapt.tool-target.v1\0");
    hasher.update(canonical_tool.as_bytes());
    hasher.update(b"\0");
    let normalized = args
        .as_object()
        .filter(|_| matches!(canonical_tool, "read" | "glob" | "grep" | "list"))
        .and_then(|args| {
            grapt_types::tool_lens::arguments::recorded_arguments(
                None,
                canonical_tool,
                args.clone(),
                Value::as_u64,
            )
        });
    if let Some(obj) = normalized.as_ref().or_else(|| args.as_object()) {
        let str_field = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| obj.get(*key).and_then(Value::as_str))
                .unwrap_or("")
        };
        let u64_field = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| obj.get(*key).and_then(Value::as_u64))
        };
        match classify_tool_action(canonical_tool) {
            ToolActionClass::Read => {
                let path = normalize_path(str_field(&["file_path", "filePath", "path"]));
                let start = u64_field(&["offset", "start_line", "line_start"]);
                let end = u64_field(&["limit", "end_line", "line_end"]);
                hasher.update(b"read\0");
                hasher.update(path.as_bytes());
                hasher.update(b"\0");
                if let Some(s) = start {
                    hasher.update(s.to_le_bytes());
                }
                hasher.update(b"\0");
                if let Some(e) = end {
                    hasher.update(e.to_le_bytes());
                }
            }
            ToolActionClass::Search => {
                let query = str_field(&["pattern", "query", "q"]);
                let path = normalize_path(str_field(&["path", "dir", "directory"]));
                let glob = str_field(&["glob", "include", "file_type", "type"]);
                hasher.update(b"search\0");
                hasher.update(query.as_bytes());
                hasher.update(b"\0");
                hasher.update(path.as_bytes());
                hasher.update(b"\0");
                hasher.update(glob.as_bytes());
            }
            ToolActionClass::Substantive | ToolActionClass::Other => {
                let canonical = grapt_store::event::canonical_string(args);
                hasher.update(canonical.as_bytes());
            }
        }
    } else {
        let canonical = grapt_store::event::canonical_string(args);
        hasher.update(canonical.as_bytes());
    }
    hasher.finalize().into()
}

fn normalize_path(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed.strip_prefix("./").unwrap_or(trimmed)
}

fn trigger_label(trigger: CompactionTrigger) -> &'static str {
    match trigger {
        CompactionTrigger::ContextOverflow => "context-overflow",
        CompactionTrigger::EmergencyHeadroom => "emergency-headroom",
        CompactionTrigger::PolicyThreshold => "policy-threshold",
        CompactionTrigger::StructuralBound => "structural-bound",
        CompactionTrigger::UserRequested => "user-requested",
    }
}

#[derive(Default)]
struct InheritedCompactions {
    v2_ids: HashSet<String>,
    v1_payloads: HashMap<String, usize>,
    call_compactions: HashSet<String>,
    unfittable_payloads: HashMap<(String, String), usize>,
}

fn is_unfittable_step(kind: &str, value: &Value) -> bool {
    match kind {
        "session.step.failed.2" => session_step_failed::decode(value).is_ok_and(|fact| {
            matches!(
                fact.reason(),
                StepTerminalReason::ContextFailure {
                    failure: ContextFailure::ContextUnfittable
                }
            )
        }),
        "session.step.failed.3" => {
            session_step_observed::decode_failed(value).is_ok_and(|observed| {
                matches!(
                    observed.fact().reason(),
                    StepTerminalReason::ContextFailure {
                        failure: ContextFailure::ContextUnfittable
                    }
                )
            })
        }
        _ => false,
    }
}

fn read_inherited_compactions(
    source: &ReadSnapshot<'_>,
    session: &SessionId,
) -> Result<InheritedCompactions, AccountingError> {
    let mut inherited = InheritedCompactions::default();
    let mut statement = source.prepare(crate::fork_boundary::SQL)?;
    let mut boundary_statement = source.prepare(crate::fork_boundary::BOUNDARY_SQL)?;
    let Some(boundary) =
        crate::fork_boundary::read(&mut statement, &mut boundary_statement, session)?
    else {
        return Ok(inherited);
    };
    if boundary.parent_seq() == ParentSeq::Nothing {
        return Ok(inherited);
    }
    let mut parent_stmt = source.prepare(
        "SELECT CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
                CASE WHEN length(CAST(data AS BLOB)) <= ?3 THEN data END
         FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND seq <= ?2
           AND type IN (
              'session.compaction.ended.1',
              'session.compaction.ended.2',
              'session.compaction.call.started.1',
              'session.step.failed.2',
              'session.step.failed.3'
           )
         ORDER BY seq LIMIT ?4",
    )?;
    let mut rows = parent_stmt.query(rusqlite::params![
        boundary.parent().as_str(),
        boundary.parent_seq().as_raw(),
        ROW_BYTES as i64,
        MAX_ACCOUNTING_ROWS as i64
    ])?;
    let mut bytes_read = 0usize;
    while let Some(row) = rows.next()? {
        let kind: Option<String> = row.get(0)?;
        let data: Option<String> = row.get(1)?;
        let (Some(kind), Some(data)) = (kind, data) else {
            continue;
        };
        bytes_read = bytes_read.saturating_add(kind.len() + data.len());
        if bytes_read > MAX_ACCOUNTING_BYTES {
            break;
        }
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        match kind.as_str() {
            "session.compaction.ended.2" => {
                if let Ok(descriptor) = session_compaction::decode(&value) {
                    inherited.v2_ids.insert(descriptor.id().as_str().to_owned());
                }
            }
            "session.compaction.ended.1" => {
                let canonical = grapt_store::event::canonical_string(&value);
                *inherited.v1_payloads.entry(canonical).or_insert(0) += 1;
            }
            "session.compaction.call.started.1" => {
                if let Ok(started) = compaction_call::decode_started_with_target(&value) {
                    inherited
                        .call_compactions
                        .insert(started.coordinates.compaction.as_str().to_owned());
                }
            }
            "session.step.failed.2" | "session.step.failed.3"
                if is_unfittable_step(&kind, &value) =>
            {
                let canonical = grapt_store::event::canonical_string(&value);
                *inherited
                    .unfittable_payloads
                    .entry((kind, canonical))
                    .or_insert(0) += 1;
            }
            _ => {}
        }
    }
    Ok(inherited)
}

#[derive(Default)]
pub(super) struct EvalScan {
    session: String,
    inherited: InheritedCompactions,
    pub(super) boundaries: Vec<CompactionBoundary>,
    pub(super) started_events: u64,
    pub(super) failed_events: u64,
    pub(super) unfittable_events: u64,
    pub(super) deterministic_fallback_events: u64,
    pub(super) compaction_call_counts: BTreeMap<String, u32>,
    identities: HashMap<ToolCallId, String>,
    projected: HashMap<ToolCallId, String>,
    called_names: HashMap<ToolCallId, String>,
    called_hashes: HashMap<ToolCallId, RequestHash>,
    artifacts: Option<FilesystemArtifactStore>,
    inputs: HashMap<ToolCallId, grapt_types::ArtifactRef>,
    pub(super) settled_tools: Vec<SettledToolCall>,
    pub(super) rows_read: usize,
    pub(super) bytes_read: usize,
    after: Option<i64>,
    pub(super) complete: bool,
}

impl EvalScan {
    fn new(
        session: &SessionId,
        inherited: InheritedCompactions,
        artifacts: Option<FilesystemArtifactStore>,
    ) -> Self {
        Self {
            session: session.as_str().to_owned(),
            inherited,
            artifacts,
            ..Self::default()
        }
    }

    fn apply_row(&mut self, seq: i64, created: i64, kind: &str, data: &str) {
        let Ok(seq_u64) = u64::try_from(seq) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if !self.apply_compaction_row(seq_u64, created, kind, &value) {
            self.apply_tool_row(seq_u64, created, kind, data, &value);
        }
    }

    fn apply_compaction_row(&mut self, seq: u64, created: i64, kind: &str, value: &Value) -> bool {
        match kind {
            "session.compaction.started.1" => {
                self.started_events = self.started_events.saturating_add(1);
            }
            "session.compaction.failed.1" => {
                self.failed_events = self.failed_events.saturating_add(1);
            }
            "session.compaction.call.started.1" => {
                if let Ok(started) = compaction_call::decode_started_with_target(value) {
                    let id = started.coordinates.compaction.as_str();
                    if self.inherited.call_compactions.contains(id) {
                        return true;
                    }
                    let count = self
                        .compaction_call_counts
                        .entry(id.to_owned())
                        .or_insert(0);
                    *count = count.saturating_add(1);
                }
            }
            "session.compaction.call.ended.1" => {}
            "session.step.failed.2" | "session.step.failed.3" => {
                self.record_unfittable_step(kind, value);
            }
            "session.compaction.ended.1" => {
                if value
                    .get("sessionID")
                    .and_then(Value::as_str)
                    .is_some_and(|sid| sid != self.session)
                {
                    return true;
                }
                let canonical = grapt_store::event::canonical_string(value);
                if let Some(remaining) = self.inherited.v1_payloads.get_mut(&canonical) {
                    if *remaining > 0 {
                        *remaining -= 1;
                        return true;
                    }
                }
                let trigger = match value.get("reason").and_then(Value::as_str) {
                    Some("auto") => Some("auto".to_owned()),
                    Some("manual") => Some("manual".to_owned()),
                    _ => Some("unknown".to_owned()),
                };
                self.boundaries.push(CompactionBoundary {
                    seq,
                    committed_ms: created,
                    compaction_id: None,
                    trigger,
                });
            }
            "session.compaction.ended.2" => {
                if let Ok(descriptor) = session_compaction::decode(value) {
                    if descriptor.source_session().as_str() != self.session
                        || self.inherited.v2_ids.contains(descriptor.id().as_str())
                    {
                        return true;
                    }
                    if descriptor.retention_policy().as_str()
                        == grapt_types::DETERMINISTIC_FALLBACK_RETENTION_POLICY
                    {
                        self.deterministic_fallback_events =
                            self.deterministic_fallback_events.saturating_add(1);
                    }
                    self.boundaries.push(CompactionBoundary {
                        seq,
                        committed_ms: created,
                        compaction_id: Some(descriptor.id().as_str().to_owned()),
                        trigger: Some(trigger_label(descriptor.trigger()).to_owned()),
                    });
                }
            }
            _ => return false,
        }
        true
    }

    fn record_unfittable_step(&mut self, kind: &str, value: &Value) {
        if !is_unfittable_step(kind, value) {
            return;
        }
        let key = (kind.to_owned(), grapt_store::event::canonical_string(value));
        if let Some(remaining) = self.inherited.unfittable_payloads.get_mut(&key) {
            if *remaining > 0 {
                *remaining -= 1;
                return;
            }
        }
        self.unfittable_events = self.unfittable_events.saturating_add(1);
    }

    fn apply_tool_row(&mut self, seq: u64, created: i64, kind: &str, data: &str, value: &Value) {
        match kind {
            "session.tool.input.started.1" | "session.tool.input.started.2" => {
                let version = if kind.ends_with(".2") { 2 } else { 1 };
                if let Ok(identity) = session_tool_identity::decode(version, value) {
                    self.identities.insert(
                        identity.call,
                        normalize_canonical_tool(identity.tool.as_str()),
                    );
                }
            }
            "session.tool.call.projected.1" => {
                if let Ok(proj) = session_tool_projection::decode(1, value) {
                    self.projected
                        .insert(proj.call, normalize_canonical_tool(proj.canonical.as_str()));
                }
            }
            "session.content.appended.1" => {
                if let Ok(fact) = session_message::decode_appended(value) {
                    if let ContentKind::Tool { call } = fact.item().kind() {
                        if fact.disposition().is_complete() {
                            self.inputs
                                .insert(call.clone(), fact.item().payload().clone());
                        } else {
                            self.inputs.remove(call);
                        }
                    }
                }
            }
            "session.tool.called.1" => {
                self.apply_inline_tool_args(value);
            }
            "session.tool.terminal.1" => self.apply_terminal(seq, created, data),
            _ => {}
        }
    }

    fn apply_inline_tool_args(&mut self, value: &Value) {
        let call = value
            .get("callID")
            .or_else(|| value.get("call"))
            .and_then(Value::as_str)
            .and_then(ToolCallId::new);
        let name = value
            .get("name")
            .or_else(|| value.get("tool"))
            .and_then(Value::as_str)
            .map(normalize_canonical_tool)
            .or_else(|| {
                call.as_ref().and_then(|c| {
                    self.projected
                        .get(c)
                        .or_else(|| self.identities.get(c))
                        .cloned()
                })
            });
        if let (Some(call), Some(name), Some(raw_args)) = (
            call,
            name,
            value.get("arguments").or_else(|| value.get("input")),
        ) {
            let args_val = match raw_args {
                Value::String(text) => {
                    serde_json::from_str::<Value>(text).unwrap_or_else(|_| raw_args.clone())
                }
                other => other.clone(),
            };
            let digest = hash_tool_target(&name, &args_val);
            self.called_hashes.insert(call.clone(), digest);
            self.called_names.insert(call, name);
        }
    }

    /// Resolve only a complete, verified input for a settled read or search.
    /// Charge even unsuccessful fetches against the bounded accounting scan.
    fn artifact_target(&mut self, call: &ToolCallId, canonical: &str) -> Option<RequestHash> {
        let reference = self.inputs.remove(call)?;
        if !matches!(
            classify_tool_action(canonical),
            ToolActionClass::Read | ToolActionClass::Search
        ) {
            return None;
        }
        let store = self.artifacts.as_ref()?;
        let length = usize::try_from(reference.length()).ok()?;
        if length > 256 * 1024 {
            return None;
        }
        self.bytes_read = self.bytes_read.saturating_add(length);
        if self.bytes_read > MAX_ACCOUNTING_BYTES {
            return None;
        }
        let page = store
            .fetch(&reference, 0, ReadBudget::new(reference.length())?)
            .ok()?;
        let args = serde_json::from_slice::<Value>(page.bytes()).ok()?;
        args.is_object().then(|| hash_tool_target(canonical, &args))
    }

    fn apply_terminal(&mut self, seq: u64, created: i64, data: &str) {
        if let StoredTerminal::Readable(fact) = StoredTerminal::read(data.as_bytes()) {
            let call = fact.call();
            let canonical = self
                .projected
                .get(call)
                .or_else(|| self.identities.get(call))
                .or_else(|| self.called_names.get(call))
                .cloned()
                .unwrap_or_else(|| "unknown".to_owned());
            let target_digest = self
                .called_hashes
                .remove(call)
                .or_else(|| self.artifact_target(call, &canonical));
            let (completed, output_digest) = match fact.outcome() {
                ToolTerminalOutcome::Completed { output } => (
                    true,
                    output
                        .as_ref()
                        .map(|art| art.reference().digest().as_str().to_owned()),
                ),
                ToolTerminalOutcome::Failed { .. }
                | ToolTerminalOutcome::Cancelled { .. }
                | ToolTerminalOutcome::ResultMissing => (false, None),
            };
            self.settled_tools.push(SettledToolCall {
                seq,
                created_ms: created,
                attempt: Some(fact.attempt().clone()),
                class: classify_tool_action(&canonical),
                is_shell: canonical == "bash",
                completed,
                target_digest,
                output_digest,
            });
        }
    }
}

impl SessionHistoryStore<'_> {
    /// Bounded read-only post-compaction recovery projection over one Session's
    /// durable history inside an active `ReadSnapshot`, capped at `snapshot.last_seq`.
    pub fn compaction_eval(
        source: &ReadSnapshot<'_>,
        session: &SessionId,
        snapshot: &AccountingSnapshot,
        artifacts: Option<FilesystemArtifactStore>,
    ) -> Result<CompactionEvalSnapshot, AccountingError> {
        if session.as_str().len() > 128 {
            return Err(AccountingError::Bound(
                "accounting session identity exceeds 128 bytes",
            ));
        }
        let inherited = read_inherited_compactions(source, session)?;
        let mut scan = EvalScan::new(session, inherited, artifacts);
        let max_seq = snapshot.last_seq.and_then(|s| i64::try_from(s).ok());
        loop {
            let query = if scan.after.is_some() {
                EVAL_NEXT_PAGE_SQL
            } else {
                EVAL_FIRST_PAGE_SQL
            };
            let mut statement = source.prepare(query).map_err(AccountingError::Prepare)?;
            let mut rows = statement
                .query(rusqlite::params![
                    session.as_str(),
                    scan.after,
                    EVAL_PAGE_ROWS as i64,
                    ROW_BYTES as i64,
                    max_seq
                ])
                .map_err(AccountingError::Query)?;
            let mut page_rows = 0usize;
            while let Some(row) = rows.next().map_err(AccountingError::Read)? {
                if scan.rows_read == MAX_ACCOUNTING_ROWS {
                    return Ok(build_eval(scan, snapshot));
                }
                let seq: i64 = row.get(0).map_err(|source| AccountingError::Column {
                    column: UnreadableColumn::Sequence,
                    source,
                })?;
                let created: i64 = row.get(1).map_err(|source| AccountingError::Column {
                    column: UnreadableColumn::Time,
                    source,
                })?;
                let kind: Option<String> =
                    row.get(2).map_err(|source| AccountingError::Column {
                        column: UnreadableColumn::EventKind,
                        source,
                    })?;
                let data: Option<String> =
                    row.get(3).map_err(|source| AccountingError::Column {
                        column: UnreadableColumn::EventData,
                        source,
                    })?;
                scan.after = Some(seq);
                scan.rows_read += 1;
                page_rows += 1;
                if let (Some(kind), Some(data)) = (kind, data) {
                    scan.bytes_read = scan.bytes_read.saturating_add(kind.len() + data.len());
                    if scan.bytes_read > MAX_ACCOUNTING_BYTES {
                        return Ok(build_eval(scan, snapshot));
                    }
                    scan.apply_row(seq, created, &kind, &data);
                    if scan.bytes_read > MAX_ACCOUNTING_BYTES {
                        return Ok(build_eval(scan, snapshot));
                    }
                }
            }
            if page_rows < EVAL_PAGE_ROWS {
                scan.complete = true;
                return Ok(build_eval(scan, snapshot));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_store::event::session_message::{
        self, AssistantMessageOpenedFact, UsageObservedFact,
    };
    use grapt_store::event::session_tool_identity::{self, ToolInputIdentity};
    use grapt_store::event::session_tool_terminal::{self, ToolTerminalFact};
    use grapt_types::{
        ArtifactDigest, ArtifactId, ArtifactRef, AttemptUsage, CaptureDisposition, StepNumber,
        TokenCount, ToolDefinitionId, ToolExecution, ToolTerminalArtifact, UsageField,
        UsageObservationPhase,
    };
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn google_inclusive_read_hashes_the_same_range_as_canonical() {
        assert_eq!(
            hash_tool_target("read", &json!({"Path":"a.rs","StartLine":8,"EndLine":10})),
            hash_tool_target("read", &json!({"path":"a.rs","offset":8,"limit":3})),
        );
    }

    fn capture_args(
        store: &FilesystemArtifactStore,
        args: Value,
    ) -> Result<ArtifactRef, Box<dyn std::error::Error>> {
        use grapt_store::artifact::{ArtifactKind, CaptureBound, Sensitivity};
        let captured = store.capture(
            std::io::Cursor::new(serde_json::to_vec(&args)?),
            CaptureBound::new(4096, 4096).ok_or("bound")?,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )?;
        Ok(captured.reference().clone())
    }

    #[test]
    fn inline_and_artifact_search_coordinates_agree() -> TestResult {
        let store =
            FilesystemArtifactStore::in_memory(Vec::new(), Box::new(grapt_store::SystemClock));
        let mut scan = EvalScan {
            artifacts: Some(store.shared_clone()),
            ..EvalScan::default()
        };
        let call = ToolCallId::new("call_search").ok_or("call")?;
        for tool in ["glob", "grep", "list"] {
            let canonical = if tool == "list" {
                json!({"path":"src"})
            } else {
                json!({"path":"src","pattern":"abc"})
            };
            let expected = hash_tool_target(tool, &canonical);
            for (path, pattern, same) in [
                ("src", "abc", true),
                ("tests", "abc", false),
                ("src", "xyz", tool == "list"),
            ] {
                let wire = if tool == "list" {
                    json!({"Path":path})
                } else {
                    json!({"Path":path,"Pattern":pattern})
                };
                scan.apply_inline_tool_args(
                    &json!({"callID":call.as_str(),"name":tool,"arguments":wire}),
                );
                let inline = scan.called_hashes[&call];
                assert_eq!(inline == expected, same);
                scan.inputs
                    .insert(call.clone(), capture_args(&store, wire)?);
                assert_eq!(scan.artifact_target(&call, tool), Some(inline));
            }
        }
        Ok(())
    }

    fn insert_event(
        conn: &rusqlite::Connection,
        session: &str,
        seq: i64,
        created: i64,
        kind: &str,
        data: &Value,
    ) -> TestResult {
        conn.execute(
            "INSERT INTO event (id, aggregate_family, aggregate_id, seq, created, type, data)
             VALUES (?1, 'session', ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                format!("evt_eval_{seq}"),
                session,
                seq,
                created,
                kind,
                data.to_string()
            ],
        )?;
        Ok(())
    }

    fn setup_db() -> Result<(tempfile::TempDir, std::path::PathBuf), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("database.sqlite3");
        let conn = rusqlite::Connection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE event(id TEXT, aggregate_family TEXT, aggregate_id TEXT, seq INTEGER, created INTEGER, type TEXT, data TEXT);
             CREATE UNIQUE INDEX event_order ON event(aggregate_family, aggregate_id, seq);",
        )?;
        Ok((dir, path))
    }

    fn make_usage(
        attempt: &str,
        fresh: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let f = |n| TokenCount::new(n).map(UsageField::reported);
        let usage = AttemptUsage::observed(
            f(fresh + cache_read + cache_write)?,
            f(fresh)?,
            f(output)?,
            UsageField::ABSENT,
            f(cache_read)?,
            f(cache_write)?,
            UsageField::ABSENT,
            UsageObservationPhase::Terminal,
        );
        Ok(session_message::encode_observed(&UsageObservedFact::new(
            PhysicalAttemptId::new(attempt).ok_or("attempt")?,
            usage,
        )))
    }

    fn terminal_with_digest(
        attempt: &str,
        call: &str,
        digest_hex: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let reference = ArtifactRef::new(
            ArtifactId::new(format!("art_{call}")).ok_or("art")?,
            128,
            ArtifactDigest::new(digest_hex).ok_or("digest")?,
        );
        let artifact = ToolTerminalArtifact::new(reference, CaptureDisposition::Complete)
            .ok_or("terminal artifact")?;
        Ok(session_tool_terminal::encode(&ToolTerminalFact::new(
            PhysicalAttemptId::new(attempt).ok_or("attempt")?,
            ToolCallId::new(call).ok_or("call")?,
            ToolTerminalOutcome::Completed {
                output: Some(artifact),
            },
        )))
    }

    fn open_attempt(
        conn: &rusqlite::Connection,
        session: &str,
        seq: i64,
        created: i64,
        attempt: &str,
        step: u32,
        msg: &str,
    ) -> TestResult {
        let open = AssistantMessageOpenedFact::new(
            PhysicalAttemptId::new(attempt).ok_or("att")?,
            StepNumber::new(step).ok_or("step")?,
            msg.parse()?,
        );
        insert_event(
            conn,
            session,
            seq,
            created,
            "session.assistant-message.opened.1",
            &session_message::encode_opened(&open),
        )
    }

    fn seed_pre_compaction(
        conn: &rusqlite::Connection,
        session: &str,
        digest_a: &str,
        digest_b: &str,
    ) -> TestResult {
        open_attempt(conn, session, 0, 1000, "pat_pre", 1, "msg_pre")?;
        insert_event(
            conn,
            session,
            1,
            1010,
            "session.tool.called.1",
            &json!({"callID":"call_read_pre","name":"Read","arguments":{"file_path":"/secret/src/lib.rs","offset":1,"limit":50}}),
        )?;
        insert_event(
            conn,
            session,
            2,
            1020,
            "session.tool.terminal.1",
            &terminal_with_digest("pat_pre", "call_read_pre", digest_a)?,
        )?;
        insert_event(
            conn,
            session,
            3,
            1030,
            "session.tool.called.1",
            &json!({"callID":"call_grep_pre","name":"Grep","arguments":{"pattern":"needle","path":"/secret/src"}}),
        )?;
        insert_event(
            conn,
            session,
            4,
            1040,
            "session.tool.terminal.1",
            &terminal_with_digest("pat_pre", "call_grep_pre", digest_b)?,
        )?;
        insert_event(
            conn,
            session,
            10,
            2000,
            "session.compaction.ended.1",
            &json!({"sessionID":session,"reason":"auto","text":"summary","recent":""}),
        )
    }

    fn seed_post_compaction(
        conn: &rusqlite::Connection,
        session: &str,
        digest_a: &str,
        digest_b: &str,
    ) -> TestResult {
        open_attempt(conn, session, 11, 2100, "pat_post_1", 2, "msg_post_1")?;
        insert_event(
            conn,
            session,
            12,
            2150,
            "session.usage.observed.2",
            &make_usage("pat_post_1", 200, 800, 0, 50)?,
        )?;
        insert_event(
            conn,
            session,
            13,
            2200,
            "session.tool.called.1",
            &json!({"callID":"call_read_post","name":"read","arguments":{"path":"/secret/src/lib.rs","offset":1,"limit":50}}),
        )?;
        insert_event(
            conn,
            session,
            14,
            2250,
            "session.tool.terminal.1",
            &terminal_with_digest("pat_post_1", "call_read_post", digest_a)?,
        )?;
        insert_event(
            conn,
            session,
            15,
            2300,
            "session.tool.called.1",
            &json!({"callID":"call_grep_post","name":"grep","arguments":{"Pattern":"needle","Path":"/secret/src"}}),
        )?;
        insert_event(
            conn,
            session,
            16,
            2350,
            "session.tool.terminal.1",
            &terminal_with_digest("pat_post_1", "call_grep_post", digest_b)?,
        )?;
        open_attempt(conn, session, 17, 2500, "pat_post_2", 3, "msg_post_2")?;
        insert_event(
            conn,
            session,
            18,
            2600,
            "session.usage.observed.2",
            &make_usage("pat_post_2", 100, 900, 0, 40)?,
        )?;
        insert_event(
            conn,
            session,
            19,
            2700,
            "session.tool.input.started.2",
            &session_tool_identity::encode(&ToolInputIdentity {
                session: session.parse()?,
                message: "msg_post_2".parse()?,
                call: ToolCallId::new("call_edit_post").ok_or("call")?,
                tool: ToolDefinitionId::new("edit").ok_or("tool")?,
                execution: ToolExecution::Local,
            }),
        )?;
        insert_event(
            conn,
            session,
            20,
            2800,
            "session.tool.terminal.1",
            &terminal_with_digest("pat_post_2", "call_edit_post", digest_b)?,
        )
    }

    #[test]
    fn windows_measure_rereads_searches_substantive_action_and_early_completion() -> TestResult {
        let (_dir, path) = setup_db()?;
        let session = "ses_eval_windows";
        let digest_a = "a".repeat(64);
        let digest_b = "b".repeat(64);
        {
            let conn = rusqlite::Connection::open(&path)?;
            seed_pre_compaction(&conn, session, &digest_a, &digest_b)?;
            seed_post_compaction(&conn, session, &digest_a, &digest_b)?;
        }

        let log = grapt_store::EventLog::open_read_only(&path)?;
        let sid: SessionId = session.parse()?;
        let eval = log.read_snapshot(|source| {
            let snap = SessionHistoryStore::accounting_snapshot(source, &sid)?;
            SessionHistoryStore::compaction_eval(source, &sid, &snap, None)
        })??;
        assert_eq!(eval.boundaries.len(), 1);
        let w5 = &eval.boundaries[0].window_5;
        assert_eq!(w5.observed_calls, 2);
        assert_eq!(w5.fresh_input_tokens, Some(300));
        assert_eq!(w5.cache_read_tokens, Some(1700));
        assert_eq!(w5.output_tokens, Some(90));
        assert!((w5.cache_read_share.ok_or("share")? - 0.85).abs() < 1e-9);
        assert_eq!(w5.unchanged_reread_count, 1);
        assert_eq!(w5.repeated_search_count, 1);
        assert_eq!(w5.calls_to_next_substantive_action, Some(2));
        assert_eq!(w5.wall_ms_to_next_substantive_action, Some(800));
        assert_eq!(w5.calls_to_next_compaction, None);
        assert_eq!(w5.early_completion, Some(true));
        assert_eq!(w5.reread_scope, "direct-read-tools-raw-args-only");
        assert_eq!(w5.missing_usage_attempts, 0);
        assert_eq!(w5.missing_fingerprint_attempts, 2);
        assert!(eval.complete);
        assert_eq!(eval.lifecycle.fallback_used, 0);
        assert_eq!(eval.lifecycle.unfittable, Some(0));
        // Privacy check: exported JSON contains no raw paths or query strings.
        let serialized = serde_json::to_string(&eval)?;
        assert!(!serialized.contains("/secret/src"));
        assert!(!serialized.contains("needle"));
        Ok(())
    }

    struct NativeToolRow<'a> {
        session: &'a str,
        msg: &'a str,
        attempt: &'a str,
        seq: i64,
        ms: i64,
        call: &'a str,
        tool: &'a str,
        args: ArtifactRef,
        outcome: ToolTerminalOutcome,
    }

    fn insert_native_tool(conn: &rusqlite::Connection, r: NativeToolRow<'_>) -> TestResult {
        insert_event(
            conn,
            r.session,
            r.seq,
            r.ms,
            "session.tool.input.started.2",
            &session_tool_identity::encode(&ToolInputIdentity {
                session: r.session.parse()?,
                message: r.msg.parse()?,
                call: ToolCallId::new(r.call).ok_or("call")?,
                tool: ToolDefinitionId::new(r.tool).ok_or("tool")?,
                execution: ToolExecution::Local,
            }),
        )?;
        let item = grapt_types::NormalizedContentItem::new(
            grapt_types::ContentOrdinal::new(r.seq as u64),
            ContentKind::Tool {
                call: ToolCallId::new(r.call).ok_or("call")?,
            },
            r.args,
        );
        let appended = session_message::ContentAppendedFact::new(
            r.msg.parse()?,
            item,
            CaptureDisposition::Complete,
        )?;
        insert_event(
            conn,
            r.session,
            r.seq + 1,
            r.ms + 1,
            "session.content.appended.1",
            &session_message::encode_appended(&appended),
        )?;
        insert_event(
            conn,
            r.session,
            r.seq + 2,
            r.ms + 2,
            "session.tool.terminal.1",
            &session_tool_terminal::encode(&ToolTerminalFact::new(
                PhysicalAttemptId::new(r.attempt).ok_or("att")?,
                ToolCallId::new(r.call).ok_or("call")?,
                r.outcome,
            )),
        )
    }

    fn completed_with_digest(
        art: &str,
        digest: &str,
    ) -> Result<ToolTerminalOutcome, Box<dyn std::error::Error>> {
        Ok(ToolTerminalOutcome::Completed {
            output: Some(
                ToolTerminalArtifact::new(
                    ArtifactRef::new(
                        ArtifactId::new(art).ok_or("art")?,
                        16,
                        ArtifactDigest::new(digest).ok_or("digest")?,
                    ),
                    CaptureDisposition::Complete,
                )
                .ok_or("term")?,
            ),
        })
    }

    fn seed_fork_boundaries(conn: &rusqlite::Connection, parent: &str, child: &str) -> TestResult {
        let parent_cmp =
            json!({"sessionID":parent,"reason":"auto","text":"parent sum","recent":""});
        insert_event(
            conn,
            parent,
            0,
            500,
            "session.compaction.ended.1",
            &parent_cmp,
        )?;
        insert_event(
            conn,
            child,
            0,
            600,
            "session.forked.2",
            &json!({"sessionID":child,"parentID":parent,"parentSeq":0}),
        )?;
        insert_event(
            conn,
            child,
            1,
            601,
            "session.compaction.ended.1",
            &parent_cmp,
        )?;
        insert_event(
            conn,
            child,
            12,
            2000,
            "session.compaction.ended.1",
            &json!({"sessionID":child,"reason":"untrusted-prose","text":"sum","recent":""}),
        )?;
        insert_event(
            conn,
            child,
            13,
            2010,
            "session.compaction.failed.1",
            &json!({"sessionID":child}),
        )?;
        open_attempt(conn, child, 2, 1000, "pat_n_pre", 1, "msg_n_pre")?;
        open_attempt(conn, child, 14, 2100, "pat_n_post", 2, "msg_n_post")
    }

    fn seed_native_fork_fixture(
        conn: &rusqlite::Connection,
        parent: &str,
        child: &str,
        store: &FilesystemArtifactStore,
    ) -> TestResult {
        seed_fork_boundaries(conn, parent, child)?;
        let d_out = "d".repeat(64);
        let fail = ToolTerminalOutcome::Failed {
            reason: grapt_types::ToolFailureReason::EffectFailed,
            detail: None,
        };
        let rows = [
            (
                "msg_n_pre",
                "pat_n_pre",
                3,
                1003,
                "call_ok",
                "read",
                completed_with_digest("art_out_ok", &d_out)?,
            ),
            (
                "msg_n_pre",
                "pat_n_pre",
                6,
                1006,
                "call_fail",
                "read",
                fail.clone(),
            ),
            (
                "msg_n_pre",
                "pat_n_pre",
                9,
                1009,
                "call_grep_fail",
                "grep",
                fail.clone(),
            ),
            (
                "msg_n_post",
                "pat_n_post",
                15,
                2115,
                "call_post_match",
                "read",
                completed_with_digest("art_out_match", &d_out)?,
            ),
            (
                "msg_n_post",
                "pat_n_post",
                18,
                2118,
                "call_post_asym",
                "read",
                ToolTerminalOutcome::Completed { output: None },
            ),
            (
                "msg_n_post",
                "pat_n_post",
                21,
                2121,
                "call_post_grep_retry",
                "grep",
                completed_with_digest("art_out_grep", &d_out)?,
            ),
            (
                "msg_n_post",
                "pat_n_post",
                24,
                2124,
                "call_post_edit_fail",
                "edit",
                fail,
            ),
        ];
        for (msg, attempt, seq, ms, call, tool, outcome) in rows {
            insert_native_tool(
                conn,
                NativeToolRow {
                    session: child,
                    msg,
                    attempt,
                    seq,
                    ms,
                    call,
                    tool,
                    args: capture_args(
                        store,
                        match (tool, seq < 12) {
                            ("grep", true) => json!({"pattern":"needle","path":"src"}),
                            ("grep", false) => json!({"Pattern":"needle","Path":"src"}),
                            ("read", true) => json!({"path":"a.rs","offset":3,"limit":2}),
                            ("read", false) => json!({"Path":"a.rs","StartLine":3,"EndLine":4}),
                            _ => json!({"path":"a.rs"}),
                        },
                    )?,
                    outcome,
                },
            )?;
        }
        Ok(())
    }

    #[test]
    fn native_tools_failed_calls_asymmetric_digests_forks_and_trigger_allowlist() -> TestResult {
        let (dir, path) = setup_db()?;
        let root = dir.path().join("artifacts");
        let key = b"eval".to_vec();
        let clock = || Box::new(grapt_store::SystemClock);
        assert!(
            FilesystemArtifactStore::open_existing(root.clone(), key.clone(), clock()).is_none()
        );
        assert!(!root.exists());
        let (parent, child) = ("ses_eval_parent", "ses_eval_child");
        {
            let conn = rusqlite::Connection::open(&path)?;
            let store = FilesystemArtifactStore::open(&root, key.clone(), clock())?;
            seed_native_fork_fixture(&conn, parent, child, &store)?;
        }
        let log = grapt_store::EventLog::open_read_only(&path)?;
        let sid: SessionId = child.parse()?;
        let store = FilesystemArtifactStore::open_existing(root, key, clock()).ok_or("store")?;
        let eval = log.read_snapshot(|source| {
            let snap = SessionHistoryStore::accounting_snapshot(source, &sid)?;
            SessionHistoryStore::compaction_eval(source, &sid, &snap, Some(store))
        })??;
        assert_eq!(eval.boundaries.len(), 1);
        assert_eq!(eval.boundaries[0].seq, 12);
        assert_eq!(eval.boundaries[0].trigger.as_deref(), Some("unknown"));
        assert_eq!(eval.lifecycle.failed, 1);
        assert_eq!(eval.lifecycle.fallback_used, 0);
        assert_eq!(eval.lifecycle.unfittable, Some(0));
        let w5 = &eval.boundaries[0].window_5;
        assert_eq!(w5.unchanged_reread_count, 1);
        assert_eq!(w5.repeated_search_count, 0);
        assert_eq!(w5.calls_to_next_substantive_action, None);
        Ok(())
    }

    #[test]
    fn cache_read_share_stays_none_when_usage_missing_or_denominator_zero() -> TestResult {
        let (_dir, path) = setup_db()?;
        let conn = rusqlite::Connection::open(&path)?;
        let session = "ses_eval_zero";
        insert_event(
            &conn,
            session,
            0,
            1000,
            "session.compaction.ended.1",
            &json!({"sessionID":session,"reason":"manual","text":"sum","recent":""}),
        )?;
        let open1 = AssistantMessageOpenedFact::new(
            PhysicalAttemptId::new("pat_missing_usage").ok_or("att")?,
            StepNumber::new(1).ok_or("step")?,
            "msg_missing".parse()?,
        );
        insert_event(
            &conn,
            session,
            1,
            1100,
            "session.assistant-message.opened.1",
            &session_message::encode_opened(&open1),
        )?;
        let open2 = AssistantMessageOpenedFact::new(
            PhysicalAttemptId::new("pat_zero_denom").ok_or("att")?,
            StepNumber::new(2).ok_or("step")?,
            "msg_zero".parse()?,
        );
        insert_event(
            &conn,
            session,
            2,
            1200,
            "session.assistant-message.opened.1",
            &session_message::encode_opened(&open2),
        )?;
        insert_event(
            &conn,
            session,
            3,
            1250,
            "session.usage.observed.2",
            &make_usage("pat_zero_denom", 0, 0, 0, 10)?,
        )?;
        drop(conn);

        let log = grapt_store::EventLog::open_read_only(&path)?;
        let sid: SessionId = session.parse()?;
        let eval = log.read_snapshot(|source| {
            let snap = SessionHistoryStore::accounting_snapshot(source, &sid)?;
            SessionHistoryStore::compaction_eval(source, &sid, &snap, None)
        })??;
        let w5 = &eval.boundaries[0].window_5;
        assert_eq!(w5.cache_read_share, None);
        assert_eq!(w5.missing_usage_attempts, 1);
        assert_eq!(w5.observed_calls, 2);
        Ok(())
    }

    fn make_v2_descriptor(
        session: &str,
        id: &str,
        source_epoch: u64,
        policy: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        use grapt_types::{
            CompactionDescriptor, CompactionDescriptorParts, CompactionId, CompactionSummary,
            ContextEpoch, ContextWindowId, NextRequestRef, RetainedHistory, RetentionPolicyVersion,
        };
        let art = ArtifactRef::new(
            ArtifactId::new(format!("art_{id}")).ok_or("art")?,
            64,
            ArtifactDigest::new("e".repeat(64)).ok_or("digest")?,
        );
        let desc = CompactionDescriptor::new(CompactionDescriptorParts {
            id: CompactionId::new(id).ok_or("id")?,
            source_session: session.parse()?,
            source_epoch: ContextEpoch::new(source_epoch),
            target_window: ContextWindowId::new(format!("cwn_{id}")).ok_or("cwn")?,
            target_epoch: ContextEpoch::new(source_epoch + 1),
            trigger: CompactionTrigger::PolicyThreshold,
            retention_policy: RetentionPolicyVersion::new(policy).ok_or("policy")?,
            summary: CompactionSummary::ClientReadable {
                artifact: art.clone(),
            },
            retained: RetainedHistory::DeterministicSelection {
                descriptor: art.clone(),
            },
            baseline: art.clone(),
            next_request: NextRequestRef::new(StepNumber::new(1).ok_or("step")?, art),
        })
        .map_err(|e| format!("{e:?}"))?;
        Ok(session_compaction::encode(&desc))
    }

    fn unfittable_v3(step: u32, ms: i64) -> Result<Value, Box<dyn std::error::Error>> {
        let fact = session_step_failed::StepFailedFact::new(
            StepNumber::new(step).ok_or("step")?,
            StepTerminalReason::ContextFailure {
                failure: ContextFailure::ContextUnfittable,
            },
        )?;
        let observed = session_step_observed::ObservedStep::new(
            fact,
            session_step_observed::CompletionObservedAt::new(grapt_types::Timestamp::from_millis(
                ms,
            ))
            .ok_or("ts")?,
        );
        Ok(session_step_observed::encode_failed(&observed)?)
    }

    fn seed_forked_unfittable_fixture(
        conn: &rusqlite::Connection,
        parent: &str,
        child: &str,
    ) -> TestResult {
        let unfit_v2 = session_step_failed::encode(&session_step_failed::StepFailedFact::new(
            StepNumber::new(1).ok_or("step")?,
            StepTerminalReason::ContextFailure {
                failure: ContextFailure::ContextUnfittable,
            },
        )?)?;
        let unfit_v3_parent = unfittable_v3(2, 1200)?;
        let parent_fb = make_v2_descriptor(
            parent,
            "cmp_parent_fb",
            0,
            grapt_types::DETERMINISTIC_FALLBACK_RETENTION_POLICY,
        )?;
        for (sess, seq, ts, kind, data) in [
            (parent, 0, 1000, "session.step.failed.2", &unfit_v2),
            (parent, 1, 1200, "session.step.failed.3", &unfit_v3_parent),
            (parent, 2, 1300, "session.compaction.ended.2", &parent_fb),
        ] {
            insert_event(conn, sess, seq, ts, kind, data)?;
        }
        insert_event(
            conn,
            child,
            0,
            1400,
            "session.forked.2",
            &json!({"sessionID":child,"parentID":parent,"parentSeq":2}),
        )?;
        for (seq, ts, kind, data) in [
            (1, 1000, "session.step.failed.2", &unfit_v2),
            (2, 1200, "session.step.failed.3", &unfit_v3_parent),
            (3, 1300, "session.compaction.ended.2", &parent_fb),
        ] {
            insert_event(conn, child, seq, ts, kind, data)?;
        }
        Ok(())
    }

    #[test]
    fn forked_child_deduplicates_inherited_unfittable_and_tracks_durable_fallback_accurately(
    ) -> TestResult {
        let (_dir, path) = setup_db()?;
        let (parent, child) = ("ses_eval_unfit_parent", "ses_eval_unfit_child");
        let conn = rusqlite::Connection::open(&path)?;
        seed_forked_unfittable_fixture(&conn, parent, child)?;
        let call_coords = |cmp: &str, att: &str| -> Result<Value, Box<dyn std::error::Error>> {
            Ok(compaction_call::encode_started(
                &compaction_call::CallCoordinates {
                    compaction: grapt_types::CompactionId::new(cmp).ok_or("cmp")?,
                    attempt: PhysicalAttemptId::new(att).ok_or("att")?,
                    step: StepNumber::new(3).ok_or("step")?,
                },
            ))
        };
        for (seq, ts, cmp, att) in [
            (4, 1500, "cmp_child_normal", "att_cn_1"),
            (5, 1510, "cmp_child_normal", "att_cn_2"),
            (7, 1600, "cmp_child_fb", "att_cf_1"),
        ] {
            insert_event(
                &conn,
                child,
                seq,
                ts,
                "session.compaction.call.started.1",
                &call_coords(cmp, att)?,
            )?;
        }
        let child_normal =
            make_v2_descriptor(child, "cmp_child_normal", 1, "scc-original-users-v4")?;
        let child_fb = make_v2_descriptor(
            child,
            "cmp_child_fb",
            2,
            grapt_types::DETERMINISTIC_FALLBACK_RETENTION_POLICY,
        )?;
        insert_event(
            &conn,
            child,
            6,
            1520,
            "session.compaction.ended.2",
            &child_normal,
        )?;
        insert_event(
            &conn,
            child,
            8,
            1620,
            "session.compaction.ended.2",
            &child_fb,
        )?;
        insert_event(
            &conn,
            child,
            9,
            1700,
            "session.step.failed.3",
            &unfittable_v3(4, 1700)?,
        )?;
        drop(conn);

        let log = grapt_store::EventLog::open_read_only(&path)?;
        let sid: SessionId = child.parse()?;
        let eval = log.read_snapshot(|source| {
            let snap = SessionHistoryStore::accounting_snapshot(source, &sid)?;
            SessionHistoryStore::compaction_eval(source, &sid, &snap, None)
        })??;
        assert!(eval.complete);
        assert_eq!(eval.boundaries.len(), 2);
        assert_eq!(eval.lifecycle.fallback_used, 1);
        assert_eq!(eval.lifecycle.unfittable, Some(1));
        Ok(())
    }
}
