//! The shipped server's file tools meet the credential stores its sandbox hides.
use super::*;
use permission_boundaries::{output, pending, reply};

const KEY: &str = "fixture-private-key";

#[test]
fn file_tools_never_send_a_credential_store_to_the_provider_unasked(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let base = root("credential-stores");
    let fixture = process_fixture::SiblingWorkspace::prepare(&base, 200_000);
    let home = base.join("account");
    fs::create_dir_all(home.join(".ssh"))?;
    let key = home.join(".ssh/id_rsa");
    fs::write(&key, KEY)?;
    fs::write(home.join("notes.txt"), "ordinary fixture note")?;
    fs::write(fixture.workspace.join("plain.txt"), "plain workspace text")?;
    std::os::unix::fs::symlink(home.join(".ssh"), fixture.workspace.join("linked"))?;
    let linked = fixture.workspace.join("linked/id_rsa");
    let step = |call, tool, arguments| Script::ToolInput {
        call,
        tool,
        arguments,
    };
    let search =
        |path: &Path| serde_json::json!({"path":path,"pattern":"fixture","include_ignored":true});
    let provider = ProviderFixture::start(vec![
        step("call_read", "read", serde_json::json!({"path":key})),
        step("call_linked", "read", serde_json::json!({"path":linked})),
        step("call_grep", "grep", search(&home.join(".ssh"))),
        step(
            "call_list",
            "list",
            serde_json::json!({"path":home.join(".ssh")}),
        ),
        step("call_home", "grep", search(&home)),
        step(
            "call_plain",
            "read",
            serde_json::json!({"path":"plain.txt"}),
        ),
        Script::Success,
        step("call_approved", "read", serde_json::json!({"path":key})),
        Script::Success,
    ]);
    let account = home.to_str().ok_or("home is not UTF-8")?;
    let mut child = fixture.spawn_with(provider.address, &[("GRAPT_TEST_HOME", account)]);
    let address = await_ready(&fixture.service, &mut child);
    let session = create_in(address, &fixture.workspace);
    let prompt = || {
        json(
            address,
            "POST",
            &format!("/api/session/{session}/prompt"),
            r#"{"text":"look for the key"}"#,
        );
    };
    // No approver is attached: each store read asks, and none is answered.
    prompt();
    permission_residuals::wait_session_idle(address, &session);
    for call in ["call_read", "call_linked", "call_grep", "call_list"] {
        let refused = output(&provider, call);
        assert!(
            refused.contains("approval unavailable"),
            "{call}: {refused}"
        );
    }
    let swept = output(&provider, "call_home");
    assert!(swept.contains("notes.txt"), "{swept}");
    assert!(output(&provider, "call_plain").contains("plain workspace text"));
    let sent = locked(&provider.bodies).concat();
    assert!(!sent.contains(KEY), "a credential reached the provider");

    let _approver = approval::Attachment::open(address, "*");
    prompt();
    let row = pending(address, &session, "call_approved");
    assert_eq!(row["metadata"]["policy"]["ownerFloor"], true);
    reply(address, &session, &row, "once");
    permission_residuals::wait_session_idle(address, &session);
    assert!(output(&provider, "call_approved").contains(KEY));
    child.stop_after_witness(&fixture.service);
    drop(child);
    process_fixture::cleanup(&base);
    Ok(())
}
