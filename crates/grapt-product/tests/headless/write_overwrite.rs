//! Deliberate overwrite through the product's permission path: replacing an
//! Author preset asks as fs.overwrite before replacing an existing file,
//! while creating one runs unasked.
use super::*;

/// The pending ask for `call`, once it appears.
pub(super) fn asked(address: SocketAddr, session: &str, call: &str) -> serde_json::Value {
    let wait = PollDeadline::new();
    wait.poll(Duration::from_millis(50), || {
        json(
            address,
            "GET",
            &format!("/api/session/{session}/permission"),
            "",
        )["data"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["source"]["callID"] == call))
            .cloned()
    })
    .unwrap_or_else(|| panic!("no permission was asked for {call}"))
}

pub(super) fn reply(address: SocketAddr, session: &str, ask: &serde_json::Value, reply: &str) {
    let id = ask["id"]
        .as_str()
        .unwrap_or_else(|| panic!("permission has no id: {ask}"));
    let body = serde_json::json!({"reply": reply}).to_string();
    assert_eq!(
        request(
            address,
            "POST",
            &format!("/api/session/{session}/permission/{id}/reply"),
            &body,
        )
        .0,
        204
    );
}

#[test]
fn an_unasked_create_never_covers_an_overwrite() {
    let _journey = process_journey_custody();
    let root = root("write-overwrite-approvals");
    prepare(&root, 120_000);
    attended(&root);
    let provider = ProviderFixture::start(vec![
        write_call("call_write_create", "notes.txt", "v1\n"),
        Script::SuccessText("created"),
        write_call("call_write_replace", "notes.txt", "v2\n"),
        Script::SuccessText("replaced"),
        write_call("call_write_again", "notes.txt", "v3\n"),
        Script::SuccessText("replaced again"),
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let _approver = approval::Attachment::open(address, "*");
    let session = create(address);

    // Creating a file runs unasked under the author preset.
    prompt(address, &session, "msg_write_create", "create notes.txt");
    permission_residuals::wait_session_idle(address, &session);
    let notes = root.join("notes.txt");
    assert_eq!(fs::read(&notes).unwrap_or_default(), b"v1\n");
    let unasked = json(
        address,
        "GET",
        &format!("/api/session/{session}/permission"),
        "",
    );
    assert_eq!(
        unasked["data"],
        serde_json::json!([]),
        "creating a file asked"
    );

    // What runs unasked for a new file never covers replacing one.
    prompt(address, &session, "msg_write_replace", "replace notes.txt");
    let replace = asked(address, &session, "call_write_replace");
    assert_eq!(replace["action"], "fs.overwrite", "{replace}");
    reply(address, &session, &replace, "session");
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(fs::read(&notes).unwrap_or_default(), b"v2\n");

    // An fs.overwrite approval for the Session covers the next overwrite.
    prompt(address, &session, "msg_write_again", "replace it again");
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(fs::read(&notes).unwrap_or_default(), b"v3\n");

    child.stop_after_witness(&root);
    drop(child);
    process_fixture::cleanup(&root);
}

#[test]
fn parallel_edits_to_one_file_both_apply() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("parallel-edits");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    attended(&root);
    let notes = root.join("notes.txt");
    fs::write(&notes, "first\nsecond\n")?;
    let first = skill_activation::tool_call_frames(
        "call_edit_first",
        "edit",
        serde_json::json!({"path": "notes.txt", "old_text": "first", "new_text": "FIRST"}),
    );
    let second = skill_activation::tool_call(
        "call_edit_second",
        "edit",
        serde_json::json!({"path": "./notes.txt", "old_text": "second", "new_text": "SECOND"}),
    );
    let provider = ProviderFixture::start(vec![Script::Raw(first + &second), Script::Success]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let _approver = approval::Attachment::open(address, "*");
    let session = create(address);
    prompt(address, &session, "msg_parallel_edits", "Edit both lines.");
    compaction_continuity::approve_batch(
        address,
        &session,
        &["call_edit_first", "call_edit_second"],
    );
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(fs::read_to_string(notes)?, "FIRST\nSECOND\n");
    child.stop_after_witness(&root);
    Ok(())
}

#[cfg(unix)]
#[test]
fn file_tools_refuse_fifos_and_read_only_edits_on_the_wire(
) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let _journey = process_journey_custody();
    let root = root("file-special-entries");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 30_000);
    unattended(&root);
    let fifo = root.join("input.pipe");
    assert!(Command::new("mkfifo").arg(&fifo).status()?.success());
    let blocked = root.join("blocked");
    fs::create_dir(&blocked)?;
    let inside = blocked.join("inside.txt");
    fs::write(&inside, "kept\n")?;
    let locked_file = root.join("locked.txt");
    fs::write(&locked_file, "original\n")?;
    fs::set_permissions(&locked_file, fs::Permissions::from_mode(0o444))?;
    let frames = skill_activation::tool_call_frames(
        "call_fifo_read",
        "read",
        serde_json::json!({"path":"input.pipe"}),
    ) + &skill_activation::tool_call_frames(
        "call_fifo_edit",
        "edit",
        serde_json::json!({"path":"input.pipe","old_text":"original","new_text":"changed"}),
    ) + &skill_activation::tool_call_frames(
        "call_directory_write",
        "write",
        serde_json::json!({"path":"blocked","content":"changed"}),
    ) + &skill_activation::tool_call(
        "call_locked_edit",
        "edit",
        serde_json::json!({"path":"locked.txt","old_text":"original","new_text":"changed"}),
    );
    let provider = ProviderFixture::start(vec![Script::Raw(frames), Script::Success]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    prompt(
        address,
        &session,
        "msg_file_special",
        "Read and edit the fixture files.",
    );
    permission_residuals::wait_session_idle(address, &session);
    let bodies = locked(&provider.bodies);
    let next: serde_json::Value =
        serde_json::from_str(bodies.get(1).ok_or("missing tool response")?)?;
    let input = next["input"].as_array().ok_or("missing provider input")?;
    for (call, reason) in [
        ("call_fifo_read", "regular file"),
        ("call_fifo_edit", "regular file"),
        ("call_directory_write", "regular file"),
        ("call_locked_edit", "read-only"),
    ] {
        let output = input
            .iter()
            .find(|row| row["type"] == "function_call_output" && row["call_id"] == call)
            .ok_or_else(|| format!("missing result for {call}"))?;
        assert!(
            output["output"].to_string().contains(reason),
            "missing {reason} for {call}: {output}"
        );
    }
    drop(bodies);
    assert!(fs::symlink_metadata(fifo)?.file_type().is_fifo());
    assert_eq!(fs::read_to_string(&inside)?, "kept\n");
    assert_eq!(fs::read_to_string(&locked_file)?, "original\n");
    assert_eq!(
        fs::metadata(locked_file)?.permissions().mode() & 0o777,
        0o444
    );
    child.stop_after_witness(&root);
    Ok(())
}

#[test]
fn google_v2_create_only_then_authorized_overwrite_and_exact_edit(
) -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    let _journey = process_journey_custody();
    let root = root("google-write-intent");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 120_000);
    attended(&root);
    let call = |id, name, args| Script::Raw(skill_activation::tool_call(id, name, args));
    let write = |id, content, overwrite: Option<bool>| {
        let mut args = json!({"Path":"notes.txt","Content":content});
        if let Some(value) = overwrite {
            args["Overwrite"] = value.into();
        }
        call(id, "write_file", args)
    };
    let provider = ProviderFixture::start(vec![
        write("call_create", "original", None),
        write("call_refuse", "lost", None),
        write("call_false", "lost", Some(false)),
        write("call_replace", "one one", Some(true)),
        call(
            "call_unique",
            "edit_file",
            json!({"Path":"notes.txt","Target":"one","Replacement":"fail"}),
        ),
        call(
            "call_all",
            "edit_file",
            json!({"Path":"notes.txt","Target":"one","Replacement":"two","ReplaceAll":true}),
        ),
        Script::Success,
    ]);
    let mut child =
        process_fixture::spawn_with(&root, provider.address, &[("GRAPT_TOOL_LENS", "google")]);
    let address = await_ready(&root, &mut child);
    let _approver = approval::Attachment::open(address, "*");
    let session = create(address);
    prompt(address, &session, "msg_google_write", "Edit notes.txt");
    let permission = asked(address, &session, "call_replace");
    assert_eq!(permission["action"], "fs.overwrite");
    let notes = root.join("notes.txt");
    assert_eq!(fs::read_to_string(&notes)?, "original");
    reply(address, &session, &permission, "once");
    compaction_continuity::approve_batch(address, &session, &["call_unique", "call_all"]);
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(fs::read_to_string(notes)?, "two two");
    child.stop_after_witness(&root);
    let bodies = locked(&provider.bodies);
    for (index, call) in [(2, "call_refuse"), (3, "call_false")] {
        let failure = native_failures::output_of(&bodies[index], call)?;
        assert!(failure.contains("Overwrite=true"), "{failure}");
    }
    let failure = native_failures::output_of(&bodies[5], "call_unique")?;
    assert!(
        failure.contains("edit_file Target occurs") && failure.contains("ReplaceAll=true"),
        "{failure}"
    );
    Ok(())
}
