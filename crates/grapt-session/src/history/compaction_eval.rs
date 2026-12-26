//! Bounded, strictly read-only 5-call and 10-call post-compaction recovery
//! projection over committed compaction boundaries, coding attempts, and
//! settled tool calls. Never exports raw paths, prompts, or tool arguments.

use std::collections::{BTreeMap, HashMap};

use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::event::{
    compaction_call, session_compaction, session_message, session_tool_identity,
    session_tool_projection,
};
use grapt_store::read_snapshot::ReadSnapshot;
use grapt_types::request_cache::RequestHash;
use grapt_types::{
    CompactionTrigger, ContentKind, PhysicalAttemptId, SessionId, ToolCallId, ToolTerminalOutcome,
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
    pub calls_to_next_substantive_action: Option<u32>,
    pub wall_ms_to_next_substantive_action: Option<i64>,
    pub calls_to_next_compaction: Option<u32>,
    pub early_completion: bool,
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
    pub unfittable: u64,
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
        "edit" | "str_replace" | "multiedit" => "edit".to_owned(),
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
    if let Some(obj) = args.as_object() {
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
                let path = str_field(&["file_path", "filePath", "path"]);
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
                let path = str_field(&["path", "dir", "directory"]);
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

fn hash_artifact_args(canonical_tool: &str, artifact_digest: &str) -> RequestHash {
    let mut hasher = Sha256::new();
    hasher.update(b"grapt.tool-artifact-args.v1\0");
    hasher.update(canonical_tool.as_bytes());
    hasher.update(b"\0");
    hasher.update(artifact_digest.as_bytes());
    hasher.finalize().into()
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
pub(super) struct EvalScan {
    pub(super) boundaries: Vec<CompactionBoundary>,
    pub(super) started_events: u64,
    pub(super) failed_events: u64,
    pub(super) compaction_call_counts: BTreeMap<String, u32>,
    identities: HashMap<ToolCallId, String>,
    projected: HashMap<ToolCallId, String>,
    called_names: HashMap<ToolCallId, String>,
    called_hashes: HashMap<ToolCallId, RequestHash>,
    content_digests: HashMap<ToolCallId, String>,
    pub(super) settled_tools: Vec<SettledToolCall>,
    pub(super) rows_read: usize,
    pub(super) bytes_read: usize,
    after: Option<i64>,
    pub(super) complete: bool,
}

impl EvalScan {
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
                    let count = self
                        .compaction_call_counts
                        .entry(started.coordinates.compaction.as_str().to_owned())
                        .or_insert(0);
                    *count = count.saturating_add(1);
                }
            }
            "session.compaction.ended.1" => {
                let trigger = value
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.boundaries.push(CompactionBoundary {
                    seq,
                    committed_ms: created,
                    compaction_id: None,
                    trigger,
                });
            }
            "session.compaction.ended.2" => {
                if let Ok(descriptor) = session_compaction::decode(value) {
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
                        self.content_digests.insert(
                            call.clone(),
                            fact.item().payload().digest().as_str().to_owned(),
                        );
                    }
                }
            }
            "session.tool.called.1" => self.apply_legacy_called(value),
            "session.tool.terminal.1" => self.apply_terminal(seq, created, data),
            _ => {}
        }
    }

    fn apply_legacy_called(&mut self, value: &Value) {
        let call = value
            .get("callID")
            .or_else(|| value.get("call"))
            .and_then(Value::as_str)
            .and_then(ToolCallId::new);
        let name = value
            .get("name")
            .or_else(|| value.get("tool"))
            .and_then(Value::as_str)
            .map(normalize_canonical_tool);
        if let (Some(call), Some(name)) = (call, name) {
            let args_val = match value.get("arguments").or_else(|| value.get("input")) {
                Some(Value::String(text)) => {
                    serde_json::from_str::<Value>(text).unwrap_or(Value::Null)
                }
                Some(other) => other.clone(),
                None => Value::Null,
            };
            let digest = hash_tool_target(&name, &args_val);
            self.called_hashes.insert(call.clone(), digest);
            self.called_names.insert(call, name);
        }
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
            let target_digest = self.called_hashes.get(call).copied().or_else(|| {
                self.content_digests
                    .get(call)
                    .map(|digest| hash_artifact_args(&canonical, digest))
            });
            let output_digest = match fact.outcome() {
                ToolTerminalOutcome::Completed { output } => output
                    .as_ref()
                    .map(|art| art.reference().digest().as_str().to_owned()),
                ToolTerminalOutcome::Failed { .. }
                | ToolTerminalOutcome::Cancelled { .. }
                | ToolTerminalOutcome::ResultMissing => None,
            };
            self.settled_tools.push(SettledToolCall {
                seq,
                created_ms: created,
                attempt: Some(fact.attempt().clone()),
                class: classify_tool_action(&canonical),
                target_digest,
                output_digest,
            });
        }
    }
}

impl SessionHistoryStore<'_> {
    /// Bounded read-only post-compaction recovery projection over one Session's
    /// durable history inside an active `ReadSnapshot`.
    pub fn compaction_eval(
        source: &ReadSnapshot<'_>,
        session: &SessionId,
        snapshot: &AccountingSnapshot,
    ) -> Result<CompactionEvalSnapshot, AccountingError> {
        if session.as_str().len() > 128 {
            return Err(AccountingError::Bound(
                "accounting session identity exceeds 128 bytes",
            ));
        }
        let mut scan = EvalScan::default();
        loop {
            let query = if scan.after.is_some() {
                "SELECT seq, created,
                    CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
                    CASE WHEN length(CAST(data AS BLOB)) <= ?4 THEN data END
                 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 AND seq > ?2
                 AND type IN (
                    'session.compaction.started.1',
                    'session.compaction.ended.1',
                    'session.compaction.ended.2',
                    'session.compaction.failed.1',
                    'session.compaction.call.started.1',
                    'session.tool.input.started.1',
                    'session.tool.input.started.2',
                    'session.tool.call.projected.1',
                    'session.tool.terminal.1',
                    'session.tool.called.1',
                    'session.content.appended.1'
                 )
                 ORDER BY seq LIMIT ?3"
            } else {
                "SELECT seq, created,
                    CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
                    CASE WHEN length(CAST(data AS BLOB)) <= ?4 THEN data END
                 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 AND type IN (
                    'session.compaction.started.1',
                    'session.compaction.ended.1',
                    'session.compaction.ended.2',
                    'session.compaction.failed.1',
                    'session.compaction.call.started.1',
                    'session.tool.input.started.1',
                    'session.tool.input.started.2',
                    'session.tool.call.projected.1',
                    'session.tool.terminal.1',
                    'session.tool.called.1',
                    'session.content.appended.1'
                 )
                 ORDER BY seq LIMIT ?3"
            };
            let mut statement = source.prepare(query).map_err(AccountingError::Prepare)?;
            let mut rows = statement
                .query(rusqlite::params![
                    session.as_str(),
                    scan.after,
                    EVAL_PAGE_ROWS as i64,
                    ROW_BYTES as i64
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
            &json!({"callID":"call_grep_post","name":"grep","arguments":{"pattern":"needle","path":"/secret/src"}}),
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
            SessionHistoryStore::compaction_eval(source, &sid, &snap)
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
        assert!(w5.early_completion);
        assert_eq!(w5.missing_usage_attempts, 0);
        assert_eq!(w5.missing_fingerprint_attempts, 2);
        // Privacy check: exported JSON contains no raw paths or query strings.
        let serialized = serde_json::to_string(&eval)?;
        assert!(!serialized.contains("/secret/src"));
        assert!(!serialized.contains("needle"));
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
            SessionHistoryStore::compaction_eval(source, &sid, &snap)
        })??;
        let w5 = &eval.boundaries[0].window_5;
        assert_eq!(w5.cache_read_share, None);
        assert_eq!(w5.missing_usage_attempts, 1);
        assert_eq!(w5.observed_calls, 2);
        Ok(())
    }
}
