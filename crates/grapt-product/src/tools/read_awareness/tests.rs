use super::*;
use grapt_engine::working_state::{ActiveEdit, ObservedRead, ReadRangeKey, WorkingState};
use grapt_types::{ArtifactId, ToolCallId};

fn call_id(id: &str) -> Result<ToolCallId, String> {
    ToolCallId::new(id).ok_or_else(|| format!("invalid call id {id}"))
}

fn art_id(id: &str) -> Result<ArtifactId, String> {
    ArtifactId::new(id).ok_or_else(|| format!("invalid artifact id {id}"))
}

#[test]
fn pointer_receipt_uses_request_wording_and_respects_force_and_trim() -> Result<(), String> {
    let sha = sha256_hex(&vec![b'a'; 2048]);
    let canon = "/ws/src/lib.rs".to_owned();
    let range = ReadRangeKey::Read {
        offset: 1,
        limit: 400,
    };
    let mut state = WorkingState::default();
    state.observed_reads.insert(
        (canon.clone(), range.clone()),
        ObservedRead {
            sha256: sha.clone(),
            call_id: call_id("call_read_1")?,
            artifact_id: Some(art_id("art_read_1")?),
            seq: 10,
            byte_len: 2100,
        },
    );

    let dup = decide_read_action(&state, &canon, "src/lib.rs", &range, &sha, 2048, false);
    let ReadAction::PointerReceipt(bytes) = dup else {
        return Err(format!("expected pointer receipt, got {dup:?}"));
    };
    let text = String::from_utf8(bytes).map_err(|e| e.to_string())?;
    assert!(text.contains("same request: offset 1, limit 400"), "{text}");
    assert!(text.contains(&sha[..12]), "{text}");
    assert!(text.contains("call_read_1"), "{text}");
    assert!(text.contains("art_read_1"), "{text}");
    assert!(text.contains("\"force\": true"), "{text}");

    // force=true or trimmed execution suppresses pointer receipts.
    assert_eq!(
        decide_read_action(&state, &canon, "src/lib.rs", &range, &sha, 2048, true),
        ReadAction::FreshPlain
    );
    // Small files (< 1 KiB) always stay inline.
    assert_eq!(
        decide_read_action(&state, &canon, "src/lib.rs", &range, &sha, 512, false),
        ReadAction::FreshPlain
    );
    Ok(())
}

#[test]
fn json_stale_notice_preserves_valid_json_edit_wording_and_hook_annotations() -> Result<(), String>
{
    let prev = call_id("call_read_prev")?;
    let notice = format_edit_stale_notice("src/lib.rs", &prev);
    assert_eq!(
        notice,
        "src/lib.rs changed on disk since call call_read_prev before this edit was applied"
    );
    assert!(!notice.contains("showing current content"));

    let raw = serde_json::json!({
        "path": "src/lib.rs",
        "sha256": sha256_hex(b"updated"),
        "exactReplacements": 1,
        "files": [{"relativePath": "src/lib.rs", "additions": 1, "deletions": 1}]
    })
    .to_string()
    .into_bytes();
    let with_stale = insert_json_stale_notice(raw, &notice);
    let annotated =
        crate::tools::annotate_success_output(with_stale, &["post-hook".to_owned()], false)?;
    let parsed: serde_json::Value =
        serde_json::from_slice(&annotated).map_err(|e| e.to_string())?;
    assert_eq!(parsed["staleNotice"], notice);
    assert_eq!(parsed["hookAnnotations"], serde_json::json!(["post-hook"]));
    assert_eq!(parsed["exactReplacements"], 1);
    assert_eq!(parsed["files"][0]["relativePath"], "src/lib.rs");

    // Self-edits (write+formatter / edit_notebook / nested edit) prevent false stale warnings.
    let sha_v1 = sha256_hex(&vec![b'a'; 2048]);
    let sha_v2 = sha256_hex(&vec![b'b'; 2048]);
    let canon = "/ws/src/mod.rs".to_owned();
    let range = ReadRangeKey::ReadLines {
        start_line: 1,
        start_column: 1,
        line_count: 400,
        structured: true,
    };
    let mut state = WorkingState {
        context_reset_boundary: Some(50),
        ..WorkingState::default()
    };
    state.prior_epoch_reads.insert(
        (canon.clone(), range.clone()),
        ObservedRead {
            sha256: sha_v1.clone(),
            call_id: call_id("call_pre_reset")?,
            artifact_id: Some(art_id("art_pre")?),
            seq: 20,
            byte_len: 2100,
        },
    );
    assert_eq!(
        decide_read_action(&state, &canon, "src/mod.rs", &range, &sha_v1, 2048, false),
        ReadAction::FreshPlain
    );
    assert_eq!(
        decide_read_action(&state, &canon, "src/mod.rs", &range, &sha_v2, 2048, true),
        ReadAction::FreshWithStaleNotice(
            "src/mod.rs changed on disk since call call_pre_reset; showing current content"
                .to_owned()
        )
    );
    state.active_edits.insert(
        canon.clone(),
        ActiveEdit {
            sha256_after: sha_v2.clone(),
            call_id: call_id("call_self_edit")?,
            seq: 60,
        },
    );
    assert_eq!(
        decide_read_action(&state, &canon, "src/mod.rs", &range, &sha_v2, 2048, false),
        ReadAction::FreshPlain
    );
    Ok(())
}
