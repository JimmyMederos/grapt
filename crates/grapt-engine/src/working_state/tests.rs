use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, Sensitivity,
};
use grapt_store::event::{
    session_compaction, session_message, session_revert, session_tool_identity,
    session_tool_terminal,
};
use grapt_store::write::{AppendInput, EventStore};
use grapt_store::AggregateId;
use grapt_types::{
    ClockAuthority, CompactionDescriptor, CompactionDescriptorParts, CompactionId,
    CompactionSummary, CompactionTrigger, ContentKind, ContentOrdinal, ContextEpoch,
    ContextWindowId, EventId, EventVersion, MessageId, NextRequestRef, NormalizedContentItem,
    PhysicalAttemptId, RetainedHistory, RetentionPolicyVersion, SessionId, StepNumber, Timestamp,
    ToolCallId, ToolDefinitionId, ToolExecution, ToolFailureReason, ToolTerminalArtifact,
    ToolTerminalOutcome,
};

use super::*;

#[derive(Debug)]
struct FixedClock;
impl ClockAuthority for FixedClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(1_788_220_800_000)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    db_path: PathBuf,
    art_path: PathBuf,
    ws_path: PathBuf,
    store: EventStore,
    artifacts: FilesystemArtifactStore,
    session: SessionId,
    next_id: AtomicU64,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("state.sqlite3");
        let art_path = dir.path().join("artifacts");
        let ws_path = dir.path().join("workspace");
        std::fs::create_dir_all(&ws_path)?;
        let mut store = EventStore::open(&db_path, "test")?;
        let session: SessionId = "ses_ws_ledger_test_01".parse()?;
        store.elect_writer(&AggregateId::Session(session.clone()))?;
        let artifacts = FilesystemArtifactStore::open(
            &art_path,
            b"working-state-key".to_vec(),
            Box::new(FixedClock),
        )?;
        Ok(Self {
            _dir: dir,
            db_path,
            art_path,
            ws_path,
            store,
            artifacts,
            session,
            next_id: AtomicU64::new(1),
        })
    }

    fn next_evt(&self) -> Result<EventId, Box<dyn std::error::Error>> {
        let n = self.next_id.fetch_add(1, Ordering::SeqCst);
        Ok(format!("evt_ws_{n:012}").parse()?)
    }

    fn append(
        &mut self,
        kind_name: &str,
        version: u32,
        data: &serde_json::Value,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let aggregate = AggregateId::Session(self.session.clone());
        let writer = self.store.fencing_token(&aggregate)?;
        let id = self.next_evt()?;
        let (appended, notices) = self.store.append(
            AppendInput {
                id: &id,
                aggregate,
                writer,
                kind_name,
                version: EventVersion::new(version).ok_or("version")?,
                created_ms: 1_788_220_800_000,
                data,
            },
            &mut [],
        )?;
        notices.discard();
        Ok(match appended {
            grapt_store::write::Appended::Committed { seq }
            | grapt_store::write::Appended::Idempotent { seq } => seq,
        })
    }

    fn capture(&self, bytes: &[u8]) -> Result<ToolTerminalArtifact, Box<dyn std::error::Error>> {
        let bound = CaptureBound::new(1024 * 1024, 64 * 1024).ok_or("bound")?;
        let captured = self.artifacts.capture(
            Cursor::new(bytes),
            bound,
            ArtifactKind::CapturedOutput,
            Sensitivity::Ordinary,
        )?;
        ToolTerminalArtifact::new(captured.reference().clone(), captured.disposition())
            .ok_or_else(|| "terminal artifact".into())
    }

    fn promote_input(&mut self, msg: &str) -> Result<u64, Box<dyn std::error::Error>> {
        self.append(
            "session.input.promoted",
            1,
            &serde_json::json!({
                "sessionID": self.session.as_str(),
                "inputID": msg,
                "text": "prompt",
            }),
        )
    }

    fn record_call(
        &mut self,
        msg: &str,
        call: &str,
        tool: &str,
        args: serde_json::Value,
        outcome: ToolTerminalOutcome,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let message: MessageId = msg.parse()?;
        let call_id = ToolCallId::new(call).ok_or("call id")?;
        let attempt = PhysicalAttemptId::new("pat_ws_test_1").ok_or("attempt")?;
        let identity = session_tool_identity::encode(&session_tool_identity::ToolInputIdentity {
            session: self.session.clone(),
            message: message.clone(),
            call: call_id.clone(),
            tool: ToolDefinitionId::new(tool).ok_or("tool definition id")?,
            execution: ToolExecution::Local,
        });
        self.append("session.tool.input.started", 2, &identity)?;

        let arg_bytes = serde_json::to_vec(&args)?;
        let arg_art = self.capture(&arg_bytes)?;
        let item = NormalizedContentItem::new(
            ContentOrdinal::new(0),
            ContentKind::Tool {
                call: call_id.clone(),
            },
            arg_art.reference().clone(),
        );
        let fact = session_message::ContentAppendedFact::new(message, item, arg_art.disposition())?;
        let appended = session_message::encode_appended(&fact);
        self.append("session.content.appended", 1, &appended)?;

        let terminal = session_tool_terminal::encode(
            &session_tool_terminal::ToolTerminalFact::new(attempt, call_id, outcome),
        );
        self.append("session.tool.terminal", 1, &terminal)
    }

    fn record_compaction(
        &mut self,
        compaction_id: &str,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let summary_art = self.capture(b"## Objective\n- compacted")?;
        let sel_art = self.capture(b"{}")?;
        let descriptor = CompactionDescriptor::new(CompactionDescriptorParts {
            id: CompactionId::new(compaction_id).ok_or("compaction id")?,
            source_session: self.session.clone(),
            source_epoch: ContextEpoch::new(0),
            target_window: ContextWindowId::new("cwn_ws_1").ok_or("window")?,
            target_epoch: ContextEpoch::new(1),
            trigger: CompactionTrigger::UserRequested,
            baseline: sel_art.reference().clone(),
            retained: RetainedHistory::DeterministicSelection {
                descriptor: sel_art.reference().clone(),
            },
            summary: CompactionSummary::ClientReadable {
                artifact: summary_art.reference().clone(),
            },
            next_request: NextRequestRef::new(
                StepNumber::new(1).ok_or("step")?,
                sel_art.reference().clone(),
            ),
            retention_policy: RetentionPolicyVersion::new("scc-original-users-v4")
                .ok_or("policy")?,
        })
        .map_err(|err| format!("{err:?}"))?;
        let payload = session_compaction::encode(&descriptor);
        self.append("session.compaction.ended", 2, &payload)
    }

    fn record_rewind(&mut self, before_msg: &str) -> Result<u64, Box<dyn std::error::Error>> {
        let before: MessageId = before_msg.parse()?;
        let fact = session_revert::RevertCommittedFact::new(self.session.clone(), before);
        let payload = session_revert::encode(&fact);
        self.append("session.revert.committed", 1, &payload)
    }

    fn write_file(&self, rel: &str, body: &str) -> Result<String, Box<dyn std::error::Error>> {
        let path = self.ws_path.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, body)?;
        Ok(canonical_path_key(&path))
    }

    fn project(&self) -> Result<WorkingState, Box<dyn std::error::Error>> {
        Ok(WorkingState::project(
            &self.store,
            &self.artifacts,
            &self.session,
            &self.ws_path,
        )?)
    }
}

fn read_text(body: &str) -> String {
    format!(
        "1: {body}\n[sha256 for patch: {}]\n",
        sha256_hex(body.as_bytes())
    )
}

#[test]
fn compaction_epoch_separates_prior_and_current_reads_and_survives_restart(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fx = Fixture::new()?;
    let body_v1 = "alpha line\n".repeat(120);
    let canon = fx.write_file("src/a.rs", &body_v1)?;
    let sha_v1 = sha256_hex(body_v1.as_bytes());

    fx.promote_input("msg_ws_1")?;
    let out1 = fx.capture(read_text(&body_v1).as_bytes())?;
    let art1_id = out1.reference().id().clone();
    fx.record_call(
        "msg_ws_1",
        "call_read_pre",
        "read",
        serde_json::json!({"path": "src/a.rs"}),
        ToolTerminalOutcome::Completed { output: Some(out1) },
    )?;

    // Pointer receipt output must NOT overwrite observed_reads.
    let ptr = fx.capture(
        b"[Unchanged file in current context: src/a.rs (lines 1..=400) -- already read in call call_read_pre.]",
    )?;
    fx.record_call(
        "msg_ws_1",
        "call_read_ptr",
        "read",
        serde_json::json!({"path": "src/a.rs"}),
        ToolTerminalOutcome::Completed { output: Some(ptr) },
    )?;

    let range = ReadRangeKey::Read {
        offset: 1,
        limit: 400,
    };
    let before_compact = fx.project()?;
    let obs = before_compact
        .lookup_current_read(&canon, &range)
        .ok_or("missing pre-compact current read")?;
    assert_eq!(obs.call_id.as_str(), "call_read_pre");
    assert_eq!(obs.artifact_id.as_ref(), Some(&art1_id));
    assert_eq!(obs.sha256, sha_v1);
    assert!(before_compact.prior_epoch_reads.is_empty());

    // Commit compaction -> pre-compaction read moves strictly to prior_epoch_reads.
    let compact_seq = fx.record_compaction("cmp_ws_epoch_1")?;
    let after_compact = fx.project()?;
    assert_eq!(after_compact.compaction_boundary, Some(compact_seq));
    assert!(
        after_compact.lookup_current_read(&canon, &range).is_none(),
        "pre-compaction read must not be treated as still verbatim in context"
    );
    assert!(after_compact
        .prior_epoch_reads
        .contains_key(&(canon.clone(), range.clone())));
    let (latest_sha, latest_call, _) = after_compact
        .latest_known_version(&canon)
        .ok_or("prior epoch read must remain available for stale-file comparison")?;
    assert_eq!(latest_sha, sha_v1);
    assert_eq!(latest_call.as_str(), "call_read_pre");

    // Re-read after compaction enters current observed_reads.
    let out2 = fx.capture(read_text(&body_v1).as_bytes())?;
    fx.record_call(
        "msg_ws_1",
        "call_read_post",
        "read",
        serde_json::json!({"path": "src/a.rs"}),
        ToolTerminalOutcome::Completed { output: Some(out2) },
    )?;
    let post = fx.project()?;
    assert_eq!(
        post.lookup_current_read(&canon, &range)
            .map(|r| r.call_id.as_str()),
        Some("call_read_post")
    );

    // Restart reconstruction from fresh read-only handles yields identical WorkingState.
    let reopened_store = EventStore::open(&fx.db_path, "test")?;
    let reopened_artifacts = FilesystemArtifactStore::open(
        &fx.art_path,
        b"working-state-key".to_vec(),
        Box::new(FixedClock),
    )?;
    let reconstructed = WorkingState::project(
        &reopened_store,
        &reopened_artifacts,
        &fx.session,
        &fx.ws_path,
    )?;
    assert_eq!(reconstructed, post);
    Ok(())
}

#[test]
fn rewind_visibility_hides_rewound_reads_edits_and_failures(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fx = Fixture::new()?;
    let keep_body = "keep\n".repeat(300);
    let cut_body = "cut\n".repeat(300);
    let keep_canon = fx.write_file("keep.rs", &keep_body)?;
    let cut_canon = fx.write_file("cut.rs", &cut_body)?;

    fx.promote_input("msg_ws_keep")?;
    let keep_out = fx.capture(read_text(&keep_body).as_bytes())?;
    fx.record_call(
        "msg_ws_keep",
        "call_keep",
        "read",
        serde_json::json!({"path": "keep.rs"}),
        ToolTerminalOutcome::Completed {
            output: Some(keep_out),
        },
    )?;

    fx.promote_input("msg_ws_cut")?;
    let cut_out = fx.capture(read_text(&cut_body).as_bytes())?;
    fx.record_call(
        "msg_ws_cut",
        "call_cut_read",
        "read",
        serde_json::json!({"path": "cut.rs"}),
        ToolTerminalOutcome::Completed {
            output: Some(cut_out),
        },
    )?;
    let edit_sha = sha256_hex(b"edited cut");
    let edit_out = fx.capture(
        serde_json::json!({"path": "cut.rs", "sha256": edit_sha})
            .to_string()
            .as_bytes(),
    )?;
    fx.record_call(
        "msg_ws_cut",
        "call_cut_edit",
        "edit",
        serde_json::json!({"path": "cut.rs"}),
        ToolTerminalOutcome::Completed {
            output: Some(edit_out),
        },
    )?;
    fx.record_call(
        "msg_ws_cut",
        "call_cut_fail",
        "shell",
        serde_json::json!({"command": "cargo test"}),
        ToolTerminalOutcome::Failed {
            reason: ToolFailureReason::EffectFailed,
            detail: None,
        },
    )?;

    // Rewind before msg_ws_cut: everything from msg_ws_cut vanishes.
    fx.record_rewind("msg_ws_cut")?;
    let state = fx.project()?;
    let range = ReadRangeKey::Read {
        offset: 1,
        limit: 400,
    };
    assert!(state.lookup_current_read(&keep_canon, &range).is_some());
    assert!(state.lookup_current_read(&cut_canon, &range).is_none());
    assert!(state.latest_known_version(&cut_canon).is_none());
    assert!(!state.active_edits.contains_key(&cut_canon));
    assert!(!state.candidate_files.contains_key(&cut_canon));
    assert!(state.unresolved_failures.is_empty());
    Ok(())
}

#[test]
fn edits_and_unresolved_failures_update_and_clear_deterministically(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fx = Fixture::new()?;
    let body = "fn main() {}\n";
    let canon = fx.write_file("main.rs", body)?;
    fx.promote_input("msg_ws_edit")?;

    let read_out = fx.capture(read_text(body).as_bytes())?;
    fx.record_call(
        "msg_ws_edit",
        "call_read_1",
        "read",
        serde_json::json!({"path": "main.rs"}),
        ToolTerminalOutcome::Completed {
            output: Some(read_out),
        },
    )?;

    let after_sha = sha256_hex(b"fn main() { println!(\"ok\"); }\n");
    let edit_out = fx.capture(
        format!(
            "[Note: main.rs changed on disk since call call_read_1; showing current content]\n{}",
            serde_json::json!({"path": "main.rs", "sha256": after_sha})
        )
        .as_bytes(),
    )?;
    fx.record_call(
        "msg_ws_edit",
        "call_edit_1",
        "edit",
        serde_json::json!({"path": "main.rs"}),
        ToolTerminalOutcome::Completed {
            output: Some(edit_out),
        },
    )?;

    // Shell failure recorded, then cleared by matching passing run.
    let fail_shell = fx.capture(b"error: failed\n\nCommand exited with code 101.")?;
    fx.record_call(
        "msg_ws_edit",
        "call_test_fail",
        "shell",
        serde_json::json!({"command": "cargo test -p demo"}),
        ToolTerminalOutcome::Completed {
            output: Some(fail_shell),
        },
    )?;
    let mid = fx.project()?;
    let (latest_sha, latest_call, _) = mid.latest_known_version(&canon).ok_or("missing edit")?;
    assert_eq!(latest_sha, after_sha);
    assert_eq!(latest_call.as_str(), "call_edit_1");
    assert_eq!(mid.unresolved_failures.len(), 1);
    assert_eq!(
        mid.unresolved_failures[0].call_id.as_str(),
        "call_test_fail"
    );

    let pass_shell = fx.capture(b"ok\n\nCommand exited with code 0.")?;
    fx.record_call(
        "msg_ws_edit",
        "call_test_pass",
        "shell",
        serde_json::json!({"command": "cargo test -p demo"}),
        ToolTerminalOutcome::Completed {
            output: Some(pass_shell),
        },
    )?;
    let final_state = fx.project()?;
    assert!(final_state.unresolved_failures.is_empty());
    Ok(())
}

#[test]
fn bounded_entry_caps_evict_oldest_records() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = WorkingState::default();
    let base_sha = sha256_hex(b"bounded");
    for i in 0..(MAX_OBSERVED_READS + 16) {
        let key = (
            format!("/ws/f_{i:04}.rs"),
            ReadRangeKey::Read {
                offset: 1,
                limit: 400,
            },
        );
        state.record_read(
            key,
            ObservedRead {
                sha256: base_sha.clone(),
                call_id: ToolCallId::new(format!("call_r_{i}")).ok_or("call")?,
                artifact_id: None,
                seq: i as u64,
                byte_len: 2048,
            },
            true,
        );
        state.record_candidate(&format!("/ws/f_{i:04}.rs"), i as u64);
        state.record_edit(
            format!("/ws/f_{i:04}.rs"),
            ActiveEdit {
                sha256_after: base_sha.clone(),
                call_id: ToolCallId::new(format!("call_e_{i}")).ok_or("call")?,
                seq: i as u64,
            },
        );
    }
    assert_eq!(state.observed_reads.len(), MAX_OBSERVED_READS);
    assert_eq!(state.candidate_files.len(), MAX_CANDIDATE_FILES);
    assert_eq!(state.active_edits.len(), MAX_ACTIVE_EDITS);
    assert!(!state.observed_reads.contains_key(&(
        "/ws/f_0000.rs".to_owned(),
        ReadRangeKey::Read {
            offset: 1,
            limit: 400,
        }
    )));
    assert!(state.observed_reads.contains_key(&(
        format!("/ws/f_{:04}.rs", MAX_OBSERVED_READS + 15),
        ReadRangeKey::Read {
            offset: 1,
            limit: 400,
        }
    )));

    for i in 0..(MAX_UNRESOLVED_FAILURES + 10) {
        state.record_failure(UnresolvedFailure {
            tool: "shell".to_owned(),
            target: Some(format!("cmd {i}")),
            call_id: ToolCallId::new(format!("call_f_{i}")).ok_or("call")?,
            artifact_id: None,
            seq: i as u64,
        });
    }
    assert_eq!(state.unresolved_failures.len(), MAX_UNRESOLVED_FAILURES);
    assert_eq!(state.unresolved_failures[0].seq, 10);
    assert_eq!(
        state.unresolved_failures.last().map(|entry| entry.seq),
        Some((MAX_UNRESOLVED_FAILURES + 9) as u64)
    );
    Ok(())
}
