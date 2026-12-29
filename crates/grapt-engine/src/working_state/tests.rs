use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, Sensitivity,
};
use grapt_store::event::{
    session_compaction, session_message, session_revert, session_tool_identity,
    session_tool_nested, session_tool_terminal,
};
use grapt_store::write::{AppendInput, EventStore};
use grapt_store::AggregateId;
use grapt_types::{
    CompactionDescriptor, CompactionDescriptorParts, CompactionId, CompactionSummary,
    CompactionTrigger, ContentKind, ContentOrdinal, ContextEpoch, ContextWindowId, EventId,
    EventVersion, MessageId, NextRequestRef, NormalizedContentItem, PhysicalAttemptId,
    RetainedHistory, RetentionPolicyVersion, SessionId, StepNumber, ToolCallId, ToolDefinitionId,
    ToolExecution, ToolSchemaVersion, ToolTerminalArtifact, ToolTerminalOutcome,
};

use super::*;
use crate::test_clock::FixedClock;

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
            Box::new(FixedClock(1_788_220_800_000)),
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

    fn append(
        &mut self,
        kind_name: &str,
        version: u32,
        data: &serde_json::Value,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let aggregate = AggregateId::Session(self.session.clone());
        let writer = self.store.fencing_token(&aggregate)?;
        let n = self.next_id.fetch_add(1, Ordering::SeqCst);
        let id: EventId = format!("evt_ws_{n:012}").parse()?;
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
        self.record_raw_call(msg, call, tool, &serde_json::to_vec(&args)?, outcome)
    }

    fn record_raw_call(
        &mut self,
        msg: &str,
        call: &str,
        tool: &str,
        args: &[u8],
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

        let arg_art = self.capture(args)?;
        let item = NormalizedContentItem::new(
            ContentOrdinal::new(0),
            ContentKind::Tool {
                call: call_id.clone(),
            },
            arg_art.reference().clone(),
        );
        let fact = session_message::ContentAppendedFact::new(message, item, arg_art.disposition())?;
        self.append(
            "session.content.appended",
            1,
            &session_message::encode_appended(&fact),
        )?;

        let terminal = session_tool_terminal::encode(
            &session_tool_terminal::ToolTerminalFact::new(attempt, call_id, outcome),
        );
        self.append("session.tool.terminal", 1, &terminal)
    }

    fn record_nested_call(
        &mut self,
        parent: &str,
        call: &str,
        tool: &str,
        args: serde_json::Value,
        output_bytes: &[u8],
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let attempt = PhysicalAttemptId::new("pat_ws_test_1").ok_or("attempt")?;
        let parent_id = ToolCallId::new(parent).ok_or("parent")?;
        let call_id = ToolCallId::new(call).ok_or("call")?;
        let input_art = self.capture(&serde_json::to_vec(&args)?)?;
        let started = session_tool_nested::NestedToolStartedFact::new(
            attempt.clone(),
            parent_id,
            call_id.clone(),
            ToolDefinitionId::new(tool).ok_or("tool")?,
            ToolSchemaVersion::new("v1").ok_or("schema")?,
            input_art,
        )?;
        self.append(
            "session.tool.nested.started",
            1,
            &session_tool_nested::encode(&started),
        )?;
        let out_art = self.capture(output_bytes)?;
        let terminal =
            session_tool_terminal::encode(&session_tool_terminal::ToolTerminalFact::new(
                attempt,
                call_id,
                ToolTerminalOutcome::Completed {
                    output: Some(out_art),
                },
            ));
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
        self.append(
            "session.compaction.ended",
            2,
            &session_compaction::encode(&descriptor),
        )
    }

    fn record_context_trimmed(&mut self) -> Result<u64, Box<dyn std::error::Error>> {
        self.append(
            "session.notice.recorded",
            1,
            &serde_json::json!({
                "sessionID": self.session.as_str(),
                "kind": "context-trimmed",
                "text": "Context was trimmed to fit the model window.",
            }),
        )
    }

    fn record_rewind(&mut self, before_msg: &str) -> Result<u64, Box<dyn std::error::Error>> {
        let before: MessageId = before_msg.parse()?;
        let fact = session_revert::RevertCommittedFact::new(self.session.clone(), before);
        self.append(
            "session.revert.committed",
            1,
            &session_revert::encode(&fact),
        )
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
fn compaction_and_context_trim_reset_active_epoch_and_survive_restart(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fx = Fixture::new()?;
    let body = "alpha line\n".repeat(120);
    let canon = fx.write_file("src/a.rs", &body)?;
    let sha = sha256_hex(body.as_bytes());
    let range = ReadRangeKey::Read {
        offset: 1,
        limit: 400,
    };

    fx.promote_input("msg_ws_1")?;
    let out1 = fx.capture(read_text(&body).as_bytes())?;
    let art1_id = out1.reference().id().clone();
    fx.record_call(
        "msg_ws_1",
        "call_read_pre",
        "read",
        serde_json::json!({"path": "src/a.rs"}),
        ToolTerminalOutcome::Completed { output: Some(out1) },
    )?;
    // Pointer receipt must NOT overwrite observed_reads.
    let ptr = fx.capture(b"[Unchanged file in current context: src/a.rs]")?;
    fx.record_call(
        "msg_ws_1",
        "call_read_ptr",
        "read",
        serde_json::json!({"path": "src/a.rs"}),
        ToolTerminalOutcome::Completed { output: Some(ptr) },
    )?;

    let before = fx.project()?;
    let obs = before
        .lookup_current_read(&canon, &range)
        .ok_or("missing pre-reset read")?;
    assert_eq!(obs.call_id.as_str(), "call_read_pre");
    assert_eq!(obs.artifact_id.as_ref(), Some(&art1_id));

    // Context-trimmed notice resets active epoch while retaining prior_epoch_reads for stale checks.
    let trim_seq = fx.record_context_trimmed()?;
    let after_trim = fx.project()?;
    assert_eq!(after_trim.context_reset_boundary, Some(trim_seq));
    assert!(after_trim.lookup_current_read(&canon, &range).is_none());
    assert_eq!(
        after_trim
            .latest_known_version(&canon)
            .map(|(s, c, _)| (s, c.as_str())),
        Some((sha.as_str(), "call_read_pre"))
    );

    // Post-trim read enters active epoch, then compaction resets again.
    let out2 = fx.capture(read_text(&body).as_bytes())?;
    fx.record_call(
        "msg_ws_1",
        "call_read_mid",
        "read",
        serde_json::json!({"path": "src/a.rs"}),
        ToolTerminalOutcome::Completed { output: Some(out2) },
    )?;
    assert_eq!(
        fx.project()?
            .lookup_current_read(&canon, &range)
            .map(|r| r.call_id.as_str()),
        Some("call_read_mid")
    );

    let compact_seq = fx.record_compaction("cmp_ws_1")?;
    let after_compact = fx.project()?;
    assert_eq!(after_compact.context_reset_boundary, Some(compact_seq));
    assert!(after_compact.lookup_current_read(&canon, &range).is_none());

    let out3 = fx.capture(read_text(&body).as_bytes())?;
    fx.record_call(
        "msg_ws_1",
        "call_read_post",
        "read",
        serde_json::json!({"path": "src/a.rs"}),
        ToolTerminalOutcome::Completed { output: Some(out3) },
    )?;
    let post = fx.project()?;
    let reopened = EventStore::open(&fx.db_path, "test")?;
    let reopened_art = FilesystemArtifactStore::open(
        &fx.art_path,
        b"working-state-key".to_vec(),
        Box::new(FixedClock(1_788_220_800_000)),
    )?;
    assert_eq!(
        WorkingState::project(&reopened, &reopened_art, &fx.session, &fx.ws_path)?,
        post
    );
    Ok(())
}

#[test]
fn truncated_read_and_oversized_read_lines_demote_to_prior_epoch_only(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fx = Fixture::new()?;
    let canon_a = fx.write_file("a.rs", "body a\n")?;
    let canon_b = fx.write_file("b.rs", "body b\n")?;
    let sha_a = sha256_hex(b"body a\n");
    let sha_b = sha256_hex(b"body b\n");
    fx.promote_input("msg_trunc")?;

    // 50 KiB-truncated `read` page (unranged and ranged markers).
    let trunc_read = format!(
        "1: body a\n[Output truncated. Continue reading with offset: 401]\n[sha256 for patch: {sha_a}]\n"
    );
    let out_read = fx.capture(trunc_read.as_bytes())?;
    fx.record_call(
        "msg_trunc",
        "call_trunc_read",
        "read",
        serde_json::json!({"path": "a.rs"}),
        ToolTerminalOutcome::Completed {
            output: Some(out_read),
        },
    )?;

    // > 64 KiB `read_lines` artifact (projection-truncated by DOCUMENT_CAP_BYTES).
    let big_lines = format!(
        "File: \"b.rs\" | sha256: {sha_b} | total_lines: 400 | start_line: 1 start_column: 1\n{}",
        "1→".to_owned() + &"x".repeat(DOCUMENT_CAP_BYTES + 2_048) + "\n[end of file]\n"
    );
    let out_lines = fx.capture(big_lines.as_bytes())?;
    fx.record_call(
        "msg_trunc",
        "call_big_lines",
        "read_lines",
        serde_json::json!({"path": "b.rs"}),
        ToolTerminalOutcome::Completed {
            output: Some(out_lines),
        },
    )?;

    let state = fx.project()?;
    let r_read = ReadRangeKey::Read {
        offset: 1,
        limit: 400,
    };
    let r_lines = ReadRangeKey::ReadLines {
        start_line: 1,
        start_column: 1,
        line_count: 400,
        structured: false,
    };
    assert!(
        state.lookup_current_read(&canon_a, &r_read).is_none(),
        "50 KiB-truncated read must not suppress repeat reads"
    );
    assert!(
        state.lookup_current_read(&canon_b, &r_lines).is_none(),
        ">64 KiB read_lines must not suppress repeat reads"
    );
    assert_eq!(
        state.latest_known_version(&canon_a).map(|(s, _, _)| s),
        Some(sha_a.as_str())
    );
    assert_eq!(
        state.latest_known_version(&canon_b).map(|(s, _, _)| s),
        Some(sha_b.as_str())
    );
    Ok(())
}

#[test]
fn formatted_write_notebook_nested_edits_and_hook_annotations_update_active_edits(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut fx = Fixture::new()?;
    let canon_w = fx.write_file("fmt.rs", "fn a() {}\n")?;
    let canon_nb = fx.write_file("book.ipynb", "{}\n")?;
    let canon_nested = fx.write_file("nested.rs", "let x = 2;\n")?;
    let canon_other = fx.write_file("other.rs", "other\n")?;
    fx.promote_input("msg_edits")?;

    // 1. Formatted `write`: files[*].sha256 reflects formatted bytes, overriding raw content hash.
    let fmt_sha = sha256_hex(b"fn a() {\n}\n");
    let write_out = fx.capture(
        serde_json::json!({
            "path": "fmt.rs",
            "bytes": 11,
            "created": true,
            "files": [{"relativePath": "fmt.rs", "sha256": fmt_sha}]
        })
        .to_string()
        .as_bytes(),
    )?;
    fx.record_call(
        "msg_edits",
        "call_write_fmt",
        "write",
        serde_json::json!({"path": "fmt.rs", "content": "fn a(){}\n"}),
        ToolTerminalOutcome::Completed {
            output: Some(write_out),
        },
    )?;

    // 2. `edit_notebook` with trailing lifecycle hook annotation block.
    let nb_sha = sha256_hex(b"{\"cells\":[]}");
    let nb_out = fx.capture(
        format!(
            "{}\n\n[Lifecycle hook annotations]\n[\"post-hook-note\"]",
            serde_json::json!({"path": "book.ipynb", "sha256": nb_sha})
        )
        .as_bytes(),
    )?;
    fx.record_call(
        "msg_edits",
        "call_nb_edit",
        "edit_notebook",
        serde_json::json!({"path": "book.ipynb"}),
        ToolTerminalOutcome::Completed {
            output: Some(nb_out),
        },
    )?;

    // 3. Nested CodeMode edit updates active_edits; nested read NEVER populates observed_reads.
    let nested_sha = sha256_hex(b"let x = 2;\n");
    fx.record_nested_call(
        "call_execute_parent",
        "call_nested_edit",
        "edit",
        serde_json::json!({"path": "nested.rs"}),
        serde_json::json!({"path": "nested.rs", "sha256": nested_sha})
            .to_string()
            .as_bytes(),
    )?;
    fx.record_nested_call(
        "call_execute_parent",
        "call_nested_read",
        "read",
        serde_json::json!({"path": "other.rs"}),
        read_text("other\n").as_bytes(),
    )?;

    let state = fx.project()?;
    assert_eq!(
        state
            .latest_known_version(&canon_w)
            .map(|(s, c, _)| (s, c.as_str())),
        Some((fmt_sha.as_str(), "call_write_fmt"))
    );
    assert_eq!(
        state
            .latest_known_version(&canon_nb)
            .map(|(s, c, _)| (s, c.as_str())),
        Some((nb_sha.as_str(), "call_nb_edit"))
    );
    assert_eq!(
        state
            .latest_known_version(&canon_nested)
            .map(|(s, c, _)| (s, c.as_str())),
        Some((nested_sha.as_str(), "call_nested_edit"))
    );
    assert!(
        state.latest_known_version(&canon_other).is_none(),
        "nested CodeMode reads must never populate observed_reads or prior_epoch_reads"
    );

    // Path-scoped projection returns only the requested file.
    let scoped = WorkingState::project_for_path(
        &fx.store,
        &fx.artifacts,
        &fx.session,
        &fx.ws_path,
        Some(&canon_w),
    )?;
    assert!(scoped.active_edits.contains_key(&canon_w));
    assert!(!scoped.active_edits.contains_key(&canon_nb));
    assert!(!scoped.active_edits.contains_key(&canon_nested));
    Ok(())
}

#[test]
fn rewind_hides_rewound_entries_and_caps_evict_oldest() -> Result<(), Box<dyn std::error::Error>> {
    let mut fx = Fixture::new()?;
    let keep = fx.write_file("keep.rs", "keep\n")?;
    let cut = fx.write_file("cut.rs", "cut\n")?;
    fx.promote_input("msg_keep")?;
    let keep_out = fx.capture(read_text("keep\n").as_bytes())?;
    fx.record_call(
        "msg_keep",
        "call_keep",
        "read",
        serde_json::json!({"path": "keep.rs"}),
        ToolTerminalOutcome::Completed {
            output: Some(keep_out),
        },
    )?;
    fx.promote_input("msg_cut")?;
    let cut_out = fx.capture(read_text("cut\n").as_bytes())?;
    fx.record_call(
        "msg_cut",
        "call_cut",
        "read",
        serde_json::json!({"path": "cut.rs"}),
        ToolTerminalOutcome::Completed {
            output: Some(cut_out),
        },
    )?;
    fx.record_rewind("msg_cut")?;
    let state = fx.project()?;
    let range = ReadRangeKey::Read {
        offset: 1,
        limit: 400,
    };
    assert!(state.lookup_current_read(&keep, &range).is_some());
    assert!(state.lookup_current_read(&cut, &range).is_none());

    let mut capped = WorkingState::default();
    let sha = sha256_hex(b"cap");
    for i in 0..(MAX_OBSERVED_READS + 8) {
        capped.record_read(
            (format!("/ws/f_{i:04}.rs"), range.clone()),
            ObservedRead {
                sha256: sha.clone(),
                call_id: ToolCallId::new(format!("call_r_{i}")).ok_or("call")?,
                artifact_id: None,
                seq: i as u64,
                byte_len: 2048,
            },
            true,
        );
        capped.record_edit(
            format!("/ws/f_{i:04}.rs"),
            ActiveEdit {
                sha256_after: sha.clone(),
                call_id: ToolCallId::new(format!("call_e_{i}")).ok_or("call")?,
                seq: i as u64,
            },
        );
    }
    assert_eq!(capped.observed_reads.len(), MAX_OBSERVED_READS);
    assert_eq!(capped.active_edits.len(), MAX_ACTIVE_EDITS);
    assert!(!capped
        .observed_reads
        .contains_key(&("/ws/f_0000.rs".to_owned(), range)));
    Ok(())
}

#[cfg(unix)]
#[test]
fn repointed_symlink_entry_is_skipped_by_working_state() -> Result<(), Box<dyn std::error::Error>> {
    let mut fx = Fixture::new()?;
    let real_b = fx.write_file("target_b.rs", "target b\n")?;
    std::os::unix::fs::symlink(fx.ws_path.join("target_b.rs"), fx.ws_path.join("alias.rs"))?;
    fx.promote_input("msg_sym")?;
    let out = fx.capture(read_text("old target a\n").as_bytes())?;
    fx.record_call(
        "msg_sym",
        "call_sym",
        "read",
        serde_json::json!({"path": "alias.rs"}),
        ToolTerminalOutcome::Completed { output: Some(out) },
    )?;
    let state = fx.project()?;
    assert!(
        state.latest_known_version(&real_b).is_none(),
        "symlinked historical path must not attach old hash to target_b.rs"
    );
    Ok(())
}

#[test]
fn google_ranges_and_mutations_use_only_the_recorded_path() -> Result<(), Box<dyn std::error::Error>>
{
    let mut fx = Fixture::new()?;
    let path = fx.write_file("actual.rs", "text")?;
    fx.promote_input("msg_ws_google")?;
    let read = fx.capture(read_text("text").as_bytes())?;
    let edit = fx.capture(
        serde_json::json!({"sha256":sha256_hex(b"after")})
            .to_string()
            .as_bytes(),
    )?;
    fx.record_call(
        "msg_ws_google",
        "call_google_read",
        "read",
        serde_json::json!({"Path":"actual.rs","StartLine":3,"EndLine":4}),
        ToolTerminalOutcome::Completed { output: Some(read) },
    )?;
    fx.record_call(
        "msg_ws_google",
        "call_google_edit",
        "edit",
        serde_json::json!({"Path":"actual.rs","Target":"other.rs","Replacement":"after"}),
        ToolTerminalOutcome::Completed { output: Some(edit) },
    )?;
    let state = fx.project()?;
    assert!(state
        .lookup_current_read(
            &path,
            &ReadRangeKey::Read {
                offset: 3,
                limit: 2
            }
        )
        .is_some());
    assert_eq!(state.active_edits.keys().collect::<Vec<_>>(), [&path]);
    Ok(())
}

#[test]
fn repaired_ranged_read_does_not_cover_the_default_window() -> Result<(), Box<dyn std::error::Error>>
{
    let mut fx = Fixture::new()?;
    let path = fx.write_file("big.rs", "text")?;
    fx.promote_input("msg_ws_range")?;
    let read = fx.capture(read_text("text").as_bytes())?;
    fx.record_raw_call(
        "msg_ws_range",
        "call_range",
        "read",
        br#"{"path":"big.rs","offset":500.0,"limit":60.0,}"#,
        ToolTerminalOutcome::Completed { output: Some(read) },
    )?;
    let state = fx.project()?;
    let lookup =
        |offset, limit| state.lookup_current_read(&path, &ReadRangeKey::Read { offset, limit });
    assert!(lookup(500, 60).is_some());
    assert!(lookup(1, 400).is_none());
    Ok(())
}

#[test]
fn syntax_repaired_edit_supersedes_the_previous_read() -> Result<(), Box<dyn std::error::Error>> {
    let mut fx = Fixture::new()?;
    let path = fx.write_file("a.rs", "first\nsecond")?;
    fx.promote_input("msg_edited")?;
    let before = fx.capture(read_text("first\nsecond").as_bytes())?;
    fx.record_call(
        "msg_edited",
        "call_before",
        "read",
        serde_json::json!({"path":"a.rs"}),
        ToolTerminalOutcome::Completed {
            output: Some(before),
        },
    )?;
    let after = sha256_hex(b"changed");
    let result = fx.capture(&serde_json::to_vec(&serde_json::json!({"sha256": after}))?)?;
    fx.record_raw_call(
        "msg_edited",
        "call_edit",
        "edit",
        br#"{"path":"a.rs","old_str":"first
second","new_str":"changed",}"#,
        ToolTerminalOutcome::Completed {
            output: Some(result),
        },
    )?;
    let state = fx.project()?;
    assert_eq!(
        state
            .latest_known_version(&path)
            .map(|(sha, call, _)| (sha, call.as_str())),
        Some((after.as_str(), "call_edit"))
    );
    Ok(())
}

#[test]
fn structured_string_reads_never_cover_plain_text() -> Result<(), Box<dyn std::error::Error>> {
    let mut fx = Fixture::new()?;
    let path = fx.write_file("s.rs", "text")?;
    fx.promote_input("msg_structured")?;
    for (id, structured) in [("call_true", "true"), ("call_invalid", "yes")] {
        let output = fx.capture(&serde_json::to_vec(
            &serde_json::json!({"sha256":sha256_hex(b"text")}),
        )?)?;
        fx.record_call(
            "msg_structured",
            id,
            "read_lines",
            serde_json::json!({"path":"s.rs","structured":structured}),
            ToolTerminalOutcome::Completed {
                output: Some(output),
            },
        )?;
    }
    let state = fx.project()?;
    let lookup = |structured| {
        state.lookup_current_read(
            &path,
            &ReadRangeKey::ReadLines {
                start_line: 1,
                start_column: 1,
                line_count: DEFAULT_READ_LINES_COUNT,
                structured,
            },
        )
    };
    assert_eq!(
        lookup(true).map(|read| read.call_id.as_str()),
        Some("call_true")
    );
    assert!(lookup(false).is_none());
    Ok(())
}
