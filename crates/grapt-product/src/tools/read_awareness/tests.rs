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
fn unchanged_large_duplicate_read_returns_pointer_receipt_and_force_overrides() -> Result<(), String>
{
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
    assert!(text.contains("src/lib.rs"), "{text}");
    assert!(text.contains("lines 1..=400"), "{text}");
    assert!(text.contains(&sha[..12]), "{text}");
    assert!(text.contains("call_read_1"), "{text}");
    assert!(text.contains("art_read_1"), "{text}");
    assert!(text.contains("\"force\": true"), "{text}");
    assert!(text.contains("history("), "{text}");

    // force=true always retrieves full content.
    assert_eq!(
        decide_read_action(&state, &canon, "src/lib.rs", &range, &sha, 2048, true),
        ReadAction::FreshPlain
    );

    // Small files (< 1 KiB) always stay inline.
    assert_eq!(
        decide_read_action(&state, &canon, "src/lib.rs", &range, &sha, 512, false),
        ReadAction::FreshPlain
    );

    // Different range returns full content.
    let next_page = ReadRangeKey::Read {
        offset: 401,
        limit: 400,
    };
    assert_eq!(
        decide_read_action(&state, &canon, "src/lib.rs", &next_page, &sha, 2048, false),
        ReadAction::FreshPlain
    );
    Ok(())
}

#[test]
fn modified_file_returns_stale_notice_and_prior_epoch_never_suppresses() -> Result<(), String> {
    let sha_v1 = sha256_hex(&vec![b'a'; 2048]);
    let sha_v2 = sha256_hex(&vec![b'b'; 2048]);
    let canon = "/ws/src/mod.rs".to_owned();
    let range = ReadRangeKey::ReadLines {
        start_line: 1,
        start_column: 1,
        line_count: 400,
        structured: false,
    };
    let mut state = WorkingState {
        compaction_boundary: Some(50),
        ..WorkingState::default()
    };
    state.prior_epoch_reads.insert(
        (canon.clone(), range.clone()),
        ObservedRead {
            sha256: sha_v1.clone(),
            call_id: call_id("call_pre_compact")?,
            artifact_id: Some(art_id("art_pre")?),
            seq: 20,
            byte_len: 2100,
        },
    );

    // Unchanged file from prior epoch: MUST return FreshPlain (never pointer receipt).
    assert_eq!(
        decide_read_action(&state, &canon, "src/mod.rs", &range, &sha_v1, 2048, false),
        ReadAction::FreshPlain
    );

    // Modified file since prior epoch: returns stale-file warning header.
    let stale = decide_read_action(&state, &canon, "src/mod.rs", &range, &sha_v2, 2048, false);
    assert_eq!(
        stale,
        ReadAction::FreshWithStaleNotice(
            "[Note: src/mod.rs changed on disk since call call_pre_compact; showing current content]\n"
                .to_owned()
        )
    );

    // After our own edit brings latest_known_version to sha_v2, reading sha_v2 is NOT stale.
    state.active_edits.insert(
        canon.clone(),
        ActiveEdit {
            sha256_after: sha_v2.clone(),
            call_id: call_id("call_own_edit")?,
            seq: 60,
        },
    );
    assert_eq!(
        decide_read_action(&state, &canon, "src/mod.rs", &range, &sha_v2, 2048, false),
        ReadAction::FreshPlain
    );
    Ok(())
}
