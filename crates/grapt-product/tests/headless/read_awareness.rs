//! End-to-end loopback tests for execution-time duplicate-read pointer receipts,
//! `force: true`, stale-file notices, compaction-epoch resets, and denied-file
//! security enforcement.
use super::*;

fn bypass(address: SocketAddr, session: &str) {
    let (status, body) = request(
        address,
        "POST",
        &format!("/api/session/{session}/preset"),
        r#"{"preset":"bypass"}"#,
    );
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
}

fn tool_outputs(body: &str) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
    let value: serde_json::Value = serde_json::from_str(body)?;
    let items = value["input"].as_array().ok_or("input missing")?;
    Ok(items
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .filter_map(|item| {
            Some((
                item["call_id"].as_str()?.to_owned(),
                item["output"].as_str()?.to_owned(),
            ))
        })
        .collect())
}

#[test]
fn duplicate_read_returns_pointer_receipt_force_overrides_and_prefix_stays_append_only(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("read-awareness-dup-force");
    prepare(&root, 120_000);
    let large_body = text_lines(b'r', 4_096);
    fs::write(root.join("large.txt"), &large_body)?;

    let provider = ProviderFixture::start(vec![
        Script::ToolRead {
            call: "call_ra_first",
            path: "large.txt",
        },
        Script::ToolRead {
            call: "call_ra_dup",
            path: "large.txt",
        },
        Script::ToolInput {
            call: "call_ra_force",
            tool: "read",
            arguments: serde_json::json!({"path": "large.txt", "force": true}),
        },
        Script::SuccessText("done"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    bypass(address, &session);
    prompt(address, &session, "msg_ra_dup", "Read large.txt");
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&root);
    drop(child);

    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 4);
    // Warm prefix remains strictly AppendOnly across all 4 steps!
    for idx in 1..bodies.len() {
        prompt_cache::assert_extends(
            &bodies[idx - 1],
            &bodies[idx],
            &format!("read-awareness step {idx}"),
        );
    }

    let outputs = tool_outputs(&bodies[3])?;
    let first = outputs
        .iter()
        .find(|(id, _)| id == "call_ra_first")
        .map(|(_, out)| out.as_str())
        .ok_or("missing first read")?;
    let dup = outputs
        .iter()
        .find(|(id, _)| id == "call_ra_dup")
        .map(|(_, out)| out.as_str())
        .ok_or("missing duplicate read")?;
    let forced = outputs
        .iter()
        .find(|(id, _)| id == "call_ra_force")
        .map(|(_, out)| out.as_str())
        .ok_or("missing forced read")?;

    assert!(first.len() >= 4_096 && first.contains("[sha256 for patch: "));
    assert!(
        dup.len() < 400
            && dup.contains("Unchanged file in current context: large.txt")
            && dup.contains("call_ra_first")
            && dup.contains("\"force\": true")
            && dup.contains("history("),
        "duplicate read should be compact pointer receipt: {dup}"
    );
    assert_eq!(
        forced, first,
        "force: true must return full unchanged content"
    );
    process_fixture::cleanup(&root);
    Ok(())
}

#[test]
fn external_modification_emits_stale_notice_on_read_and_edit_without_prefix_mutation(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("read-awareness-stale");
    prepare(&root, 120_000);
    let mut initial = text_lines(b's', 2_048);
    initial.extend_from_slice(b"ANCHOR_LINE\n");
    fs::write(root.join("tracked.txt"), &initial)?;

    let provider = ProviderFixture::start(vec![
        Script::ToolRead {
            call: "call_stale_read_1",
            path: "tracked.txt",
        },
        Script::SuccessText("first read done"),
        Script::ToolRead {
            call: "call_stale_read_2",
            path: "tracked.txt",
        },
        Script::SuccessText("second read done"),
        Script::ToolInput {
            call: "call_stale_edit",
            tool: "edit",
            arguments: serde_json::json!({
                "path": "tracked.txt",
                "old_text": "ANCHOR_LINE",
                "new_text": "EDITED_LINE"
            }),
        },
        Script::SuccessText("edit done"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    bypass(address, &session);

    prompt(address, &session, "msg_stale_1", "Read tracked.txt");
    permission_residuals::wait_session_idle(address, &session);

    // Mutate file externally before second read.
    let mut v2 = text_lines(b'm', 2_048);
    v2.extend_from_slice(b"ANCHOR_LINE\n");
    fs::write(root.join("tracked.txt"), &v2)?;

    prompt(address, &session, "msg_stale_2", "Re-read tracked.txt");
    permission_residuals::wait_session_idle(address, &session);

    // Mutate file externally again before edit.
    let mut v3 = text_lines(b'z', 2_048);
    v3.extend_from_slice(b"ANCHOR_LINE\n");
    fs::write(root.join("tracked.txt"), &v3)?;

    prompt(address, &session, "msg_stale_3", "Edit tracked.txt");
    permission_residuals::wait_session_idle(address, &session);

    child.stop_after_witness(&root);
    drop(child);

    let bodies = locked(&provider.bodies).clone();
    assert_eq!(bodies.len(), 6);
    for idx in 1..bodies.len() {
        prompt_cache::assert_extends(
            &bodies[idx - 1],
            &bodies[idx],
            &format!("stale-file step {idx}"),
        );
    }

    let outputs = tool_outputs(&bodies[5])?;
    let read2 = outputs
        .iter()
        .find(|(id, _)| id == "call_stale_read_2")
        .map(|(_, out)| out.as_str())
        .ok_or("missing second read")?;
    assert!(
        read2.starts_with(
            "[Note: tracked.txt changed on disk since call call_stale_read_1; showing current content]\n"
        ) && read2.contains("mmmmmmmmmm"),
        "modified file must return fresh content with stale notice: {read2}"
    );
    let edit_out = outputs
        .iter()
        .find(|(id, _)| id == "call_stale_edit")
        .map(|(_, out)| out.as_str())
        .ok_or("missing edit output")?;
    assert!(
        edit_out.starts_with(
            "[Note: tracked.txt changed on disk since call call_stale_read_2; showing current content]\n"
        ) && edit_out.contains("\"exactReplacements\":1"),
        "stale edit must include leading stale notice and edit receipt: {edit_out}"
    );
    process_fixture::cleanup(&root);
    Ok(())
}

#[test]
fn post_compaction_reread_returns_full_content_not_pointer_receipt(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("read-awareness-compact");
    prepare(&root, 120_000);
    fs::write(root.join("epoch.txt"), text_lines(b'e', 4_096))?;

    let provider = ProviderFixture::start(vec![
        Script::ToolRead {
            call: "call_epoch_before",
            path: "epoch.txt",
        },
        Script::SuccessText("read before compaction"),
        Script::SuccessText("## Objective\n- continue reading epoch.txt"),
        Script::ToolRead {
            call: "call_epoch_after",
            path: "epoch.txt",
        },
        Script::SuccessText("read after compaction"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    bypass(address, &session);

    prompt(address, &session, "msg_ep_1", "Read epoch.txt");
    manual_compaction::assert_carried(&root, "msg_ep_1", "session.execution.succeeded.1");
    child.stop_after_witness(&root);
    drop(child);

    // Admit manual compaction offline and restart (also verifies restart reconstruction).
    manual_compaction::admit_offline(&root, &session);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    bypass(address, &session);

    prompt(address, &session, "msg_ep_2", "Re-read epoch.txt");
    manual_compaction::assert_carried(&root, "msg_ep_2", "session.execution.succeeded.1");
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&root);
    drop(child);

    let bodies = locked(&provider.bodies).clone();
    let last_body = bodies.last().ok_or("missing final body")?;
    let outputs = tool_outputs(last_body)?;
    let after = outputs
        .iter()
        .find(|(id, _)| id == "call_epoch_after")
        .map(|(_, out)| out.as_str())
        .ok_or("missing post-compaction read output")?;
    assert!(
        after.len() >= 4_096
            && after.contains("[sha256 for patch: ")
            && !after.contains("Unchanged file in current context"),
        "post-compaction read must return full content: {after}"
    );
    process_fixture::cleanup(&root);
    Ok(())
}

#[test]
fn denied_permission_never_returns_cached_pointer_receipt() -> Result<(), Box<dyn std::error::Error>>
{
    let _journey = process_journey_custody();
    let root = root("read-awareness-denied");
    prepare(&root, 120_000);
    let config_path = root.join("grapt.jsonc");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&config_path)?)?;
    config["permission"] = serde_json::json!({"read": "ask"});
    fs::write(&config_path, config.to_string())?;
    fs::write(root.join("guarded.txt"), text_lines(b'g', 4_096))?;

    let provider = ProviderFixture::start(vec![
        Script::ToolRead {
            call: "call_guard_allow",
            path: "guarded.txt",
        },
        Script::ToolRead {
            call: "call_guard_deny",
            path: "guarded.txt",
        },
        Script::SuccessText("stopped after denial"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let _approver = approval::Attachment::open(address, "*");
    let session = create(address);

    prompt(address, &session, "msg_guard", "Read guarded.txt twice");
    // Approve the first read once (not always), then reject the second read!
    let first = permission_boundaries::pending(address, &session, "call_guard_allow");
    permission_boundaries::reply(address, &session, &first, "once");

    let second = permission_boundaries::pending(address, &session, "call_guard_deny");
    permission_boundaries::reply(address, &session, &second, "reject");
    permission_residuals::wait_session_idle(address, &session);
    child.stop_after_witness(&root);
    drop(child);

    let bodies = locked(&provider.bodies).clone();
    let last_body = bodies.last().ok_or("missing final body")?;
    let outputs = tool_outputs(last_body)?;
    let allowed = outputs
        .iter()
        .find(|(id, _)| id == "call_guard_allow")
        .map(|(_, out)| out.as_str())
        .ok_or("missing allowed call output")?;
    assert!(
        allowed.len() >= 4_096 && allowed.contains("[sha256 for patch: "),
        "first approved read must return full content: {allowed}"
    );
    let denied = outputs
        .iter()
        .find(|(id, _)| id == "call_guard_deny")
        .map(|(_, out)| out.as_str())
        .ok_or("missing denied call output")?;
    assert!(
        denied.contains("rejected") && !denied.contains("Unchanged file in current context"),
        "revoked permission must be denied, never return pointer receipt: {denied}"
    );
    process_fixture::cleanup(&root);
    Ok(())
}
