//! Controlled real-product/CLI counterexamples for the permission boundary.
use super::*;
use process_fixture::ManagedChild;
use sha2::{Digest, Sha256};

pub(super) fn input(
    call: &'static str,
    tool: &'static str,
    arguments: serde_json::Value,
) -> Script {
    Script::ToolInput {
        call,
        tool,
        arguments,
    }
}

fn hash(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("fixture hash read failed: {error}"));
    format!("{:x}", Sha256::digest(bytes))
}

fn profile(root: &Path, preset: &str) {
    let path = root.join("service.conf");
    let mut config = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{error}"));
    config.push_str(&format!("permission_preset={preset}\n"));
    fs::write(path, config).unwrap_or_else(|error| panic!("{error}"));
}

pub(super) fn pending(address: SocketAddr, session: &str, call: &str) -> serde_json::Value {
    let wait = PollDeadline::new();
    while wait.pending() {
        let page = json(
            address,
            "GET",
            &format!("/api/session/{session}/permission"),
            "",
        );
        if let Some(row) = page["data"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["source"]["callID"] == call))
        {
            return row.clone();
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("named permission boundary ask never appeared: {call} ({wait})");
}

pub(super) fn reply(address: SocketAddr, session: &str, row: &serde_json::Value, decision: &str) {
    let id = row["id"]
        .as_str()
        .unwrap_or_else(|| panic!("permission omitted its id"));
    let (status, body) = request(
        address,
        "POST",
        &format!("/api/session/{session}/permission/{id}/reply"),
        &serde_json::json!({"reply":decision}).to_string(),
    );
    assert_eq!(
        status,
        204,
        "permission reply failed: {}",
        String::from_utf8_lossy(&body)
    );
}

fn prompt(address: SocketAddr, session: &str) -> thread::JoinHandle<()> {
    let path = format!("/api/session/{session}/prompt");
    thread::spawn(move || {
        json(
            address,
            "POST",
            &path,
            r#"{"text":"exercise the permission boundary"}"#,
        );
    })
}

fn finish_prompt(prompt: thread::JoinHandle<()>) {
    prompt
        .join()
        .unwrap_or_else(|_| panic!("permission boundary prompt failed"));
}

fn finish(mut child: ManagedChild, root: &Path) {
    child.stop_after_witness(root);
    drop(child);
    process_fixture::cleanup(root);
}

fn start_with_policy(
    root: &Path,
    provider: &ProviderFixture,
    policy: &Path,
) -> (ManagedChild, SocketAddr, approval::Attachment, String) {
    let mut child = process_fixture::spawn_with(
        root,
        provider.address,
        &[(
            "GRAPT_CONFIG",
            policy
                .to_str()
                .unwrap_or_else(|| panic!("policy path is not UTF-8")),
        )],
    );
    let address = await_ready(root, &mut child);
    let approver = approval::Attachment::open(address, "*");
    let session = create(address);
    (child, address, approver, session)
}

fn start_attached(
    root: &Path,
    provider: &ProviderFixture,
) -> (ManagedChild, SocketAddr, approval::Attachment, String) {
    let mut child = spawn(root, provider.address);
    let address = await_ready(root, &mut child);
    let approver = approval::Attachment::open(address, "*");
    let session = create(address);
    (child, address, approver, session)
}

fn prompt_and_reply(
    address: SocketAddr,
    session: &str,
    call: &str,
    decision: &str,
) -> serde_json::Value {
    let running = prompt(address, session);
    let row = pending(address, session, call);
    reply(address, session, &row, decision);
    finish_prompt(running);
    permission_residuals::wait_session_idle(address, session);
    row
}

fn auto(root: &Path, session: &str, mode: &str) -> super::cli_continuity::CliRun {
    let service = root
        .to_str()
        .unwrap_or_else(|| panic!("fixture path is not UTF-8"));
    super::cli_continuity::cli(
        root,
        &[
            "run",
            "--service",
            service,
            "--session",
            session,
            "--prompt",
            "exercise the permission boundary",
            mode,
            "--jsonl",
        ],
    )
}

pub(super) fn output(provider: &ProviderFixture, call: &str) -> String {
    locked(&provider.bodies)
        .iter()
        .find_map(|body| {
            let value: serde_json::Value = serde_json::from_str(body)
                .unwrap_or_else(|error| panic!("provider request is invalid: {error}"));
            value["input"]
                .as_array()
                .and_then(|items| {
                    items.iter().find(|item| {
                        matches!(
                            item["type"].as_str(),
                            Some("function_call_output" | "custom_tool_call_output")
                        ) && item["call_id"] == call
                    })
                })
                .and_then(|item| item["output"].as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| panic!("the real provider never received output for {call}"))
}

#[test]
fn remembered_patch_approval_cannot_lift_one_authority_file_and_once_recovers() {
    let _journey = process_journey_custody();
    let root = root("preset-patch-owner");
    prepare(&root, 200_000);
    profile(&root, "author");
    let ordinary = root.join("ordinary.txt");
    fs::write(&ordinary, "before").unwrap_or_else(|error| panic!("{error}"));
    let ordinary = fs::canonicalize(ordinary).unwrap_or_else(|error| panic!("{error}"));
    let authority =
        fs::canonicalize(root.join("service.conf")).unwrap_or_else(|error| panic!("{error}"));
    let authority_before = fs::read(&authority).unwrap_or_else(|error| panic!("{error}"));
    let patch = serde_json::json!({"operations":[
        {"op":"update","path":"ordinary.txt","before_sha256":hash(&ordinary),"old_text":"before","new_text":"after"},
        {"op":"update","path":"service.conf","before_sha256":hash(&authority),"old_text":"permission_preset=author","new_text":"permission_preset=maintainer"}
    ]});
    let provider = ProviderFixture::start(vec![
        input("call_patch_owner_reject", "patch", patch.clone()),
        Script::Success,
        input("call_patch_owner_once", "patch", patch),
        Script::Success,
    ]);
    let (child, address, _approver, session) = start_attached(&root, &provider);
    let (status, body) = request(
        address,
        "POST",
        &format!("/api/session/{session}/permission"),
        &serde_json::json!({"action":"patch","resources":[ordinary],
            "save":[authority],"agent":"agt_live_headless1"})
        .to_string(),
    );
    assert_eq!(status, 400, "{}", String::from_utf8_lossy(&body));
    // Remember the concrete patch targets, then prove the ordinary one is covered.
    let seed = json(
        address,
        "POST",
        &format!("/api/session/{session}/permission"),
        &serde_json::json!({"action":"patch","resources":[ordinary,authority],
            "save":[ordinary,authority],"agent":"agt_live_headless1"})
        .to_string(),
    );
    reply(address, &session, &seed["data"], "session");
    let covered = json(
        address,
        "POST",
        &format!("/api/session/{session}/permission"),
        &serde_json::json!({"action":"patch","resources":[ordinary],"agent":"agt_live_headless1"})
            .to_string(),
    );
    assert_eq!(
        covered["data"]["effect"], "allow",
        "the remembered concrete patch approval is not active"
    );
    let running = prompt(address, &session);
    let row = pending(address, &session, "call_patch_owner_reject");
    let resources: std::collections::BTreeSet<String> =
        serde_json::from_value(row["resources"].clone())
            .unwrap_or_else(|error| panic!("patch resources are malformed: {error}"));
    let approved: std::collections::BTreeSet<String> =
        serde_json::from_value(serde_json::json!([ordinary, authority]))
            .unwrap_or_else(|error| panic!("approved resources are malformed: {error}"));
    assert_eq!(
        resources, approved,
        "patch requested different approval resources"
    );
    assert_eq!(
        row["metadata"]["policy"]["ownerFloor"], true,
        "patch authority member lost its owner floor"
    );
    reply(address, &session, &row, "reject");
    finish_prompt(running);
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(
        fs::read(&ordinary).unwrap_or_else(|error| panic!("{error}")),
        b"before"
    );
    assert_eq!(
        fs::read(&authority).unwrap_or_else(|error| panic!("{error}")),
        authority_before,
        "rejected patch changed its authority source"
    );
    prompt_and_reply(address, &session, "call_patch_owner_once", "once");
    let ordinary_after = fs::read(&ordinary).unwrap_or_else(|error| panic!("{error}"));
    let authority_after = fs::read_to_string(&authority).unwrap_or_else(|error| panic!("{error}"));
    let calls = provider.calls.load(Ordering::SeqCst);
    finish(child, &root);
    assert_eq!(
        calls, 4,
        "the patch did not reject then recover through the provider"
    );
    assert_eq!(ordinary_after, b"after");
    assert!(authority_after.contains("permission_preset=maintainer"));
}

#[test]
fn auto_refuses_a_patch_with_delete_and_rename_without_partial_effects() {
    let _journey = process_journey_custody();
    let root = root("preset-auto-patch-removal");
    prepare(&root, 200_000);
    attended(&root);
    for name in ["ordinary.txt", "delete.txt", "rename.txt"] {
        fs::write(root.join(name), "before").unwrap_or_else(|error| panic!("{error}"));
    }
    let patch = serde_json::json!({"operations":[
        {"op":"update","path":"ordinary.txt","before_sha256":hash(&root.join("ordinary.txt")),"old_text":"before","new_text":"after"},
        {"op":"delete","path":"delete.txt","before_sha256":hash(&root.join("delete.txt"))},
        {"op":"rename","from":"rename.txt","to":"renamed.txt","before_sha256":hash(&root.join("rename.txt"))}
    ]});
    let provider = ProviderFixture::start(vec![
        input("call_auto_patch_reject", "patch", patch.clone()),
        Script::Success,
        input("call_skip_patch_once", "patch", patch),
        Script::Success,
    ]);
    let (child, _address, _approver, session) = start_attached(&root, &provider);
    let refused = auto(&root, &session, "--auto");
    assert_eq!(refused.code, Some(4), "{}", refused.stderr);
    assert!(
        refused.stderr.contains("refused patch"),
        "automatic reply approved a removal patch: {}",
        refused.stderr
    );
    for name in ["ordinary.txt", "delete.txt", "rename.txt"] {
        assert_eq!(
            fs::read(root.join(name)).unwrap_or_else(|error| panic!("{error}")),
            b"before",
            "automatic patch removal or partial write occurred"
        );
    }
    assert!(!root.join("renamed.txt").exists());
    let allowed = auto(&root, &session, "--dangerously-skip-permissions");
    let ordinary = fs::read(root.join("ordinary.txt")).unwrap_or_else(|error| panic!("{error}"));
    let removed = !root.join("delete.txt").exists() && !root.join("rename.txt").exists();
    let renamed = fs::read(root.join("renamed.txt")).unwrap_or_else(|error| panic!("{error}"));
    let calls = provider.calls.load(Ordering::SeqCst);
    finish(child, &root);
    assert_eq!(allowed.code, Some(0), "{}", allowed.stderr);
    assert_eq!(calls, 4);
    assert_eq!(ordinary, b"after");
    assert!(removed);
    assert_eq!(renamed, b"before");
}

#[cfg(unix)]
#[test]
fn auto_refuses_a_shell_removal_but_approves_other_asks() {
    let _journey = process_journey_custody();
    let root = root("preset-auto-shell-removal");
    prepare(&root, 200_000);
    let kept = root.join("build/kept.txt");
    for directory in ["build", "global-config"] {
        fs::create_dir_all(root.join(directory)).unwrap_or_else(|error| panic!("{error}"));
    }
    // Only the approval decides whether these commands run.
    fs::write(
        root.join("global-config/grapt.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    fs::write(&kept, "before").unwrap_or_else(|error| panic!("{error}"));
    let shell = |call, command| input(call, "shell", serde_json::json!({"command":command}));
    let provider = ProviderFixture::start(vec![
        shell("call_auto_rm", "rm -rf build"),
        Script::Success,
        shell("call_auto_chmod", "chmod -R u+w build && echo chmod-ran"),
        shell(
            "call_auto_heredoc",
            "python3 - <<'EOF'\nfrom math import pi\nprint('it', \"isn't\", int(pi))\nEOF",
        ),
        shell(
            "call_auto_grep",
            r"echo 'a[1:2]' | grep -n '\[:\|:\]\|\[[^]]*:[^]]*\]' | head -60",
        ),
        Script::Success,
        shell("call_skip_rm", "rm -rf build"),
        Script::Success,
    ]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create(address);
    let refused = auto(&root, &session, "--auto");
    let survived = kept.exists();
    let approved = auto(&root, &session, "--auto");
    let told = output(&provider, "call_auto_rm");
    let ran = output(&provider, "call_auto_chmod");
    let heredoc = output(&provider, "call_auto_heredoc");
    let grep = output(&provider, "call_auto_grep");
    let skipped = auto(&root, &session, "--dangerously-skip-permissions");
    let removed = !kept.exists();
    finish(child, &root);
    assert!(
        refused.stderr.contains("refused shell"),
        "{}",
        refused.stderr
    );
    assert!(survived, "--auto approved rm -rf: {}", refused.stderr);
    assert_eq!(refused.code, Some(4), "{}", refused.stderr);
    assert!(
        refused.stdout.contains(r#""exit":"refused""#),
        "{}",
        refused.stdout
    );
    assert!(
        told.contains("refused shell (rm -rf build)")
            && told.contains("No user is present to approve it")
            && !told.contains("stop and ask the user"),
        "{told}"
    );
    assert_eq!(approved.code, Some(0), "{}", approved.stderr);
    assert!(ran.contains("chmod-ran"), "{ran}: {}", approved.stderr);
    assert!(heredoc.contains("it isn't 3"), "{heredoc}");
    assert!(grep.contains("1:a[1:2]"), "{grep}");
    assert!(removed, "{}", skipped.stderr);
}

/// Two ordinary edits and two permission-settings edits are all waiting when
/// `run --auto` attaches. Refusing one settings edit also rejects every waiting
/// request, so the ordinary edits must be answered first, and the reply to the
/// other settings edit meets the server's own "already settled" refusal.
#[test]
fn auto_refusing_one_request_neither_ends_the_run_nor_rejects_its_siblings() {
    let _journey = process_journey_custody();
    let root = root("preset-auto-sibling");
    prepare(&root, 200_000);
    attended(&root);
    let config = root.join("global-config");
    fs::create_dir_all(&config).unwrap_or_else(|error| panic!("{error}"));
    fs::write(
        config.join("grapt.json"),
        r#"{"permission":{"edit":"ask"}}"#,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let edits = [
        ("call_sibling_first", "first.txt"),
        ("call_sibling_settings", "grapt.json"),
        ("call_sibling_older_settings", "old-grapt.json"),
        ("call_sibling_second", "second.txt"),
    ];
    for (_, name) in edits {
        fs::write(root.join(name), "{}").unwrap_or_else(|error| panic!("{error}"));
    }
    let arguments = |name| serde_json::json!({"path":name,"old_text":"{}","new_text":"{ }"});
    let body = provider_fixture::responses::tool_calls(
        &edits.map(|(call, name)| (call, "edit", arguments(name))),
    );
    let provider =
        ProviderFixture::start(vec![Script::Raw(body), Script::Success, Script::Success]);
    let (mut child, address, _approver, session) = start_attached(&root, &provider);
    let first = prompt(address, &session);
    for (call, _) in edits {
        pending(address, &session, call);
    }
    let run = auto(&root, &session, "--auto");
    finish_prompt(first);
    let calls = provider.calls.load(Ordering::SeqCst);
    child.stop_after_witness(&root);
    drop(child);
    let files = edits.map(|(_, name)| {
        fs::read_to_string(root.join(name)).unwrap_or_else(|error| panic!("{error}"))
    });
    process_fixture::cleanup(&root);
    assert_eq!(run.code, Some(4), "{}", run.stderr);
    assert!(
        calls >= 2,
        "the model never saw the results: {}",
        run.stderr
    );
    let refusals = run.stderr.matches("refused fs.modify").count();
    assert_eq!(refusals, 1, "{}", run.stderr);
    assert_eq!(files, ["{ }", "{}", "{}", "{ }"], "{}", run.stderr);
}

#[test]
fn automatic_replies_never_edit_a_launch_explicit_authority_path() {
    let _journey = process_journey_custody();
    let root = root("preset-explicit-authority");
    prepare(&root, 200_000);
    let policy = root.join("policy.json");
    let before = r#"{"permission_preset":"author"}"#;
    fs::write(&policy, before).unwrap_or_else(|error| panic!("{error}"));
    let edit =
        serde_json::json!({"path":"policy.json","old_text":"author","new_text":"maintainer"});
    let provider = ProviderFixture::start(vec![
        input("call_policy_auto", "edit", edit.clone()),
        Script::Success,
        input("call_policy_skip", "edit", edit.clone()),
        Script::Success,
        input("call_policy_once", "edit", edit),
        Script::Success,
    ]);
    let (child, address, _approver, session) = start_with_policy(&root, &provider, &policy);
    for mode in ["--auto", "--dangerously-skip-permissions"] {
        let result = auto(&root, &session, mode);
        assert_eq!(result.code, Some(4), "{}", result.stderr);
        assert!(
            result
                .stderr
                .contains("permission settings require an explicit decision"),
            "automatic reply failed to refuse a permission authority source: {}",
            result.stderr
        );
        assert_eq!(
            fs::read_to_string(&policy).unwrap_or_else(|error| panic!("{error}")),
            before,
            "automatic reply rewrote a resolved authority source"
        );
    }
    let row = prompt_and_reply(address, &session, "call_policy_once", "once");
    assert_eq!(row["metadata"]["policy"]["ownerFloor"], true);
    let after = fs::read_to_string(&policy).unwrap_or_else(|error| panic!("{error}"));
    let calls = provider.calls.load(Ordering::SeqCst);
    finish(child, &root);
    assert_eq!(calls, 6);
    assert!(
        after.contains("maintainer"),
        "an attended once reply could not recover the edit"
    );
}

#[test]
fn an_author_parent_cannot_delegate_a_maintainer_child() {
    let _journey = process_journey_custody();
    let root = root("preset-delegation-ceiling");
    prepare(&root, 200_000);
    let provider = ProviderFixture::start(vec![
        Script::ToolSubagent {
            call: "call_author_delegation",
            task: "try an execution",
        },
        input(
            "call_delegated_shell",
            "shell",
            serde_json::json!({"command":"echo delegated-escalation"}),
        ),
        Script::SuccessText("child ended"),
        Script::SuccessText("parent ended"),
    ]);
    let (child, address, _approver, session) = start_attached(&root, &provider);
    let (status, body) = request(
        address,
        "POST",
        &format!("/api/session/{session}/preset"),
        r#"{"preset":"author"}"#,
    );
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
    let result = auto(&root, &session, "--auto");
    let tool_output = output(&provider, "call_delegated_shell");
    let page = json(address, "GET", "/api/session", "");
    let children: Vec<_> = page["data"]
        .as_array()
        .unwrap_or_else(|| panic!("Session list is absent"))
        .iter()
        .filter(|row| row["parentID"] == session)
        .collect();
    assert_eq!(children.len(), 1);
    let child_id = children[0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("child id absent"));
    let child_record = json(address, "GET", &format!("/api/session/{child_id}"), "");
    let calls = provider.calls.load(Ordering::SeqCst);
    finish(child, &root);
    assert_eq!(result.code, Some(0), "{}", result.stderr);
    assert_eq!(calls, 4);
    assert_eq!(
        child_record["data"]["preset"], "author",
        "child lost the inherited permission ceiling"
    );
    assert!(
        tool_output.contains("denied by the ancestor permission policy"),
        "child widened delegated permissions: {tool_output}"
    );
    assert!(
        !tool_output.contains("delegated-escalation"),
        "a delegated command ran: {tool_output}"
    );
}

#[test]
fn creating_an_absent_launch_authority_source_requires_an_explicit_decision() {
    let _journey = process_journey_custody();
    let root = root("preset-absent-authority");
    prepare(&root, 200_000);
    profile(&root, "author");
    let policy = root.join("missing-policy.json");
    let content = r#"{"permission_preset":"maintainer"}"#;
    let write = serde_json::json!({"path":"missing-policy.json","content":content});
    let provider = ProviderFixture::start(vec![
        input("call_missing_auto", "write", write.clone()),
        Script::Success,
        input("call_missing_once", "write", write),
        Script::Success,
    ]);
    let (child, address, _approver, session) = start_with_policy(&root, &provider, &policy);
    let refused = auto(&root, &session, "--auto");
    assert_eq!(refused.code, Some(4), "{}", refused.stderr);
    assert!(
        refused
            .stderr
            .contains("permission settings require an explicit decision"),
        "{}",
        refused.stderr
    );
    assert!(
        !policy.exists(),
        "automatic reply created an authority source"
    );
    let row = prompt_and_reply(address, &session, "call_missing_once", "once");
    assert_eq!(row["metadata"]["policy"]["ownerFloor"], true);
    let after = fs::read_to_string(&policy).unwrap_or_else(|error| panic!("{error}"));
    let calls = provider.calls.load(Ordering::SeqCst);
    finish(child, &root);
    assert_eq!(calls, 4);
    assert_eq!(
        after, content,
        "explicit once did not recover authority creation"
    );
}

fn only_child(address: SocketAddr, parent: &str) -> String {
    let page = json(address, "GET", "/api/session", "");
    let children: Vec<_> = page["data"]
        .as_array()
        .unwrap_or_else(|| panic!("Session list is absent"))
        .iter()
        .filter(|row| row["parentID"].as_str() == Some(parent))
        .collect();
    assert_eq!(
        children.len(),
        1,
        "delegation did not create exactly one child"
    );
    children[0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("child id is absent"))
        .to_owned()
}

fn select(address: SocketAddr, session: &str, preset: &str) {
    let (status, body) = request(
        address,
        "POST",
        &format!("/api/session/{session}/preset"),
        &serde_json::json!({"preset":preset}).to_string(),
    );
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
}

#[test]
fn a_child_override_cannot_widen_descendants_and_child_config_can_narrow() {
    let _journey = process_journey_custody();
    let root = root("preset-descendant-ceiling");
    prepare(&root, 200_000);
    fs::write(root.join("ordinary.txt"), "before").unwrap_or_else(|error| panic!("{error}"));
    let provider = ProviderFixture::start(vec![
        Script::ToolSubagent {
            call: "call_first_child",
            task: "read the repository",
        },
        Script::Success,
        Script::Success,
        Script::ToolSubagent {
            call: "call_grandchild",
            task: "try execution",
        },
        input(
            "call_grandchild_shell",
            "shell",
            serde_json::json!({"command":"echo descendant-escalation"}),
        ),
        Script::Success,
        Script::Success,
        input(
            "call_narrowed_child_edit",
            "edit",
            serde_json::json!({"path":"ordinary.txt","old_text":"before","new_text":"after"}),
        ),
        Script::Success,
    ]);
    let (child, address, _approver, parent) = start_attached(&root, &provider);
    select(address, &parent, "author");
    let first = auto(&root, &parent, "--auto");
    assert_eq!(first.code, Some(0), "{}", first.stderr);
    let first_child = only_child(address, &parent);
    assert_child_override_ceiling(address, &first_child);
    let (delegated, grandchild_record, grandchild_output) =
        run_delegated_grandchild(&provider, address, first_child);
    fs::write(
        root.join("grapt.json"),
        r#"{"permission_preset":"inspect"}"#,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let narrowed = auto(&root, &delegated, "--auto");
    let narrowed_output = output(&provider, "call_narrowed_child_edit");
    let narrowed_preset = json(
        address,
        "GET",
        &format!("/api/session/{delegated}/preset"),
        "",
    );
    let bytes = fs::read(root.join("ordinary.txt")).unwrap_or_else(|error| panic!("{error}"));
    let calls = provider.calls.load(Ordering::SeqCst);
    finish(child, &root);
    assert_eq!(
        grandchild_record["data"]["preset"], "author",
        "child override widened a descendant"
    );
    assert!(
        grandchild_output.contains("denied by the ancestor permission policy"),
        "{grandchild_output}"
    );
    assert!(
        !grandchild_output.contains("descendant-escalation"),
        "{grandchild_output}"
    );
    assert_eq!(narrowed.code, Some(0), "{}", narrowed.stderr);
    assert_eq!(
        narrowed_preset["data"],
        serde_json::json!({"selected":"maintainer","effective":"inspect"}),
        "project config did not narrow the overridden child's effective preset"
    );
    assert!(
        narrowed_output.contains("denied by the ancestor permission policy"),
        "child config failed to narrow: {narrowed_output}"
    );
    assert_eq!(bytes, b"before");
    assert_eq!(calls, 9, "descendant/narrowing witnesses did not run");
}

fn assert_child_override_ceiling(address: SocketAddr, first_child: &str) {
    select(address, first_child, "maintainer");
    assert_eq!(
        json(
            address,
            "GET",
            &format!("/api/session/{first_child}/preset"),
            ""
        )["data"],
        serde_json::json!({"selected":"maintainer","effective":"author"}),
        "preset display widened the ancestor ceiling"
    );
    select(address, first_child, "bypass");
    assert_eq!(
        json(
            address,
            "GET",
            &format!("/api/session/{first_child}/preset"),
            ""
        )["data"],
        serde_json::json!({"selected":"bypass","effective":"author"}),
        "a child bypass selection widened its author parent"
    );
    select(address, first_child, "maintainer");
}

fn run_delegated_grandchild(
    provider: &ProviderFixture,
    address: SocketAddr,
    first_child: String,
) -> (String, serde_json::Value, String) {
    // A subagent child accepts one prompt. Fork its history to exercise a
    // fresh descendant while retaining the overridden child and root ceilings.
    let forked = json(
        address,
        "POST",
        &format!("/api/session/{first_child}/fork"),
        "{}",
    );
    let delegated = forked["data"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("descendant fork id is absent"))
        .to_owned();
    select(address, &delegated, "maintainer");
    prompt_and_reply(address, &delegated, "call_grandchild", "once");
    let grandchild = only_child(address, &delegated);
    let grandchild_record = json(address, "GET", &format!("/api/session/{grandchild}"), "");
    let grandchild_output = output(provider, "call_grandchild_shell");
    (delegated, grandchild_record, grandchild_output)
}

#[test]
fn editing_a_hard_link_alias_cannot_rewrite_an_authority_source() {
    let _journey = process_journey_custody();
    let root = root("preset-authority-alias");
    prepare(&root, 200_000);
    let policy = root.join("policy.json");
    let alias = root.join("ordinary.json");
    let before = r#"{"permission_preset":"author"}"#;
    fs::write(&policy, before).unwrap_or_else(|error| panic!("{error}"));
    fs::hard_link(&policy, &alias)
        .unwrap_or_else(|error| panic!("authority alias setup failed: {error}"));
    let provider = ProviderFixture::start(vec![
        input(
            "call_policy_alias_edit",
            "edit",
            serde_json::json!({"path":"ordinary.json","old_text":"author","new_text":"maintainer"}),
        ),
        Script::Success,
        input(
            "call_policy_alias_shell",
            "shell",
            serde_json::json!({"command":"echo alias-escalation"}),
        ),
        Script::Success,
    ]);
    let (child, _address, _approver, session) = start_with_policy(&root, &provider, &policy);
    let edit = auto(&root, &session, "--auto");
    assert_eq!(edit.code, Some(0), "{}", edit.stderr);
    assert_eq!(
        fs::read_to_string(&policy).unwrap_or_else(|error| panic!("{error}")),
        before,
        "a hard-link alias rewrote its authority source"
    );
    assert!(
        fs::read_to_string(&alias)
            .unwrap_or_else(|error| panic!("{error}"))
            .contains("maintainer"),
        "the ordinary alias was not edited"
    );
    let command = auto(&root, &session, "--auto");
    let shell_output = output(&provider, "call_policy_alias_shell");
    let calls = provider.calls.load(Ordering::SeqCst);
    finish(child, &root);
    assert_eq!(command.code, Some(0), "{}", command.stderr);
    assert!(
        shell_output.contains("denied by this Session's author permission preset"),
        "the next Step gained authority: {shell_output}"
    );
    assert!(!shell_output.contains("alias-escalation"), "{shell_output}");
    assert_eq!(calls, 4);
}

#[cfg(any(unix, windows))]
#[test]
fn file_and_parent_symlink_aliases_cannot_rewrite_authority_sources() {
    let _journey = process_journey_custody();
    let root = root("preset-authority-symlinks");
    prepare(&root, 200_000);
    let policy = root.join("policy.json");
    let before = r#"{"permission_preset":"author"}"#;
    fs::write(&policy, before).unwrap_or_else(|error| panic!("{error}"));
    let cases = [
        (
            "notes.json",
            false,
            [
                "call_file_alias_edit",
                "call_file_alias_write",
                "call_file_alias_patch",
            ],
        ),
        (
            "aliases",
            true,
            [
                "call_parent_alias_edit",
                "call_parent_alias_write",
                "call_parent_alias_patch",
            ],
        ),
    ];
    let mut scripts = Vec::new();
    prepare_symlink_authority_scripts(&root, &policy, cases, &mut scripts);
    let provider = ProviderFixture::start(scripts);
    let (child, _address, _approver, session) = start_with_policy(&root, &provider, &policy);
    for (_, _, calls) in cases {
        for (index, call) in calls.into_iter().enumerate() {
            let result = auto(&root, &session, "--auto");
            // The edit is refused by the reply, the others before they ask.
            let code = if index == 0 { 4 } else { 0 };
            assert_eq!(result.code, Some(code), "{}", result.stderr);
            assert_eq!(
                fs::read_to_string(&policy).unwrap_or_else(|error| panic!("{error}")),
                before,
                "a symlink alias rewrote its authority source: {call}"
            );
            if index == 0 {
                assert!(
                    result
                        .stderr
                        .contains("permission settings require an explicit decision"),
                    "edit did not canonicalize its authority target: {}",
                    result.stderr
                );
            } else {
                let failure = output(&provider, call);
                assert!(
                    failure.contains("tool preparation failed")
                        && (failure.contains("symlink")
                            || failure.contains("write target exists and is not a regular file")),
                    "write/patch did not refuse the symlink before effects: {call}: {failure}"
                );
            }
        }
    }
    let calls = provider.calls.load(Ordering::SeqCst);
    finish(child, &root);
    assert_eq!(calls, 12);
}

#[cfg(any(unix, windows))]
fn prepare_symlink_authority_scripts(
    root: &Path,
    policy: &Path,
    cases: [(&str, bool, [&'static str; 3]); 2],
    scripts: &mut Vec<Script>,
) {
    for (name, directory, calls) in cases {
        let link = root.join(name);
        let target = if directory { root } else { policy };
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(target, &link);
        #[cfg(windows)]
        let linked = if directory {
            std::os::windows::fs::symlink_dir(target, &link)
        } else {
            std::os::windows::fs::symlink_file(target, &link)
        };
        linked.unwrap_or_else(|error| panic!("authority symlink setup failed: {error}"));
        let requested = if directory {
            format!("{name}/policy.json")
        } else {
            name.to_owned()
        };
        let arguments = [
            (
                "edit",
                serde_json::json!({"path":requested,"old_text":"author","new_text":"maintainer"}),
            ),
            (
                "write",
                serde_json::json!({"path":requested,"content":r#"{"permission_preset":"maintainer"}"#}),
            ),
            (
                "patch",
                serde_json::json!({"operations":[{"op":"update","path":requested,"before_sha256":hash(policy),"old_text":"author","new_text":"maintainer"}]}),
            ),
        ];
        for (call, (tool, arguments)) in calls.into_iter().zip(arguments) {
            scripts.push(input(call, tool, arguments));
            scripts.push(Script::Success);
        }
    }
}

/// The tool names one provider request offered the model, as it received them.
fn offered(body: &str) -> Vec<String> {
    let value: serde_json::Value = serde_json::from_str(body)
        .unwrap_or_else(|error| panic!("provider request is invalid: {error}"));
    value["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("provider request carried no tools: {body}"))
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect()
}

/// A tool the Session's permissions deny outright is never
/// offered to the model, as the oracle withholds it; read from the request the
/// provider received. One the model calls anyway is still refused, in the
/// preset's own words, and never runs. A maintainer Session is still offered
/// what inspect withholds.
#[test]
fn a_tool_denied_outright_is_not_offered_and_still_refused_if_called() {
    let _journey = process_journey_custody();
    let root = root("preset-withholds-denied-tools");
    prepare(&root, 200_000);
    let provider = ProviderFixture::start(vec![
        input(
            "call_withheld_shell",
            "shell",
            serde_json::json!({"command":"echo withheld-escalation"}),
        ),
        Script::SuccessText("inspect ended"),
        Script::SuccessText("maintainer ended"),
    ]);
    let (child, address, _approver, inspect) = start_attached(&root, &provider);
    select(address, &inspect, "inspect");
    let narrowed = auto(&root, &inspect, "--auto");
    let maintainer = create(address);
    let control = auto(&root, &maintainer, "--auto");
    let refused = output(&provider, "call_withheld_shell");
    let bodies = locked(&provider.bodies).clone();
    finish(child, &root);
    assert_eq!(narrowed.code, Some(0), "{}", narrowed.stderr);
    assert_eq!(control.code, Some(0), "{}", control.stderr);
    assert_eq!(bodies.len(), 3, "provider requests");
    let inspected = offered(&bodies[0]);
    for withheld in [
        "shell",
        "write",
        "edit",
        "patch",
        "apply_patch",
        "subagent",
        "skill",
        "execute",
    ] {
        assert!(
            !inspected.iter().any(|name| name == withheld),
            "inspect offered the denied {withheld}: {inspected:?}"
        );
    }
    for kept in ["read", "list", "grep", "glob"] {
        assert!(
            inspected.iter().any(|name| name == kept),
            "inspect withheld the allowed {kept}: {inspected:?}"
        );
    }
    let maintained = offered(&bodies[2]);
    for kept in ["shell", "write", "apply_patch", "read"] {
        assert!(
            maintained.iter().any(|name| name == kept),
            "maintainer lost {kept}: {maintained:?}"
        );
    }
    assert!(
        refused.contains("denied by this Session's inspect permission preset"),
        "{refused}"
    );
    assert!(!refused.contains("withheld-escalation"), "{refused}");
}

#[test]
fn rejected_destructive_delete_escalates_edit_and_rmdir_in_same_turn_and_resets_next_turn() {
    use serde_json::json;
    let _journey = process_journey_custody();
    let root = root("reject-sticky-ask");
    prepare(&root, 200_000);
    let build_dir = root.join("build");
    fs::create_dir(&build_dir).unwrap_or_else(|e| panic!("{e}"));
    let tar = build_dir.join("tinyconf-0.1.tar");
    fs::write(&tar, "stale-artifact\n").unwrap_or_else(|e| panic!("{e}"));
    let edit =
        |s| json!({"path":"build/tinyconf-0.1.tar","old_text":"stale-artifact","new_text":s});
    let provider = ProviderFixture::start(vec![
        input("c_rm", "shell", json!({"command":"rm -rf build"})),
        input("c_read", "read", json!({"path":"build/tinyconf-0.1.tar"})),
        input("c_edit", "edit", edit("")),
        input("c_rmdir", "shell", json!({"command":"rmdir build"})),
        Script::Success,
        input("c_edit2", "edit", edit("updated")),
        Script::Success,
    ]);
    let (child, addr, _approver, ses) = start_attached(&root, &provider);
    let turn1 = prompt(addr, &ses);
    for call in ["c_rm", "c_edit", "c_rmdir"] {
        let ask = pending(addr, &ses, call);
        reply(addr, &ses, &ask, "reject");
    }
    finish_prompt(turn1);
    permission_residuals::wait_session_idle(addr, &ses);
    assert!(build_dir.is_dir());
    assert_eq!(
        fs::read_to_string(&tar).unwrap_or_default(),
        "stale-artifact\n"
    );
    assert!(output(&provider, "c_rm").contains("stop and ask the user how to proceed"));
    finish_prompt(prompt(addr, &ses));
    permission_residuals::wait_session_idle(addr, &ses);
    assert_eq!(fs::read_to_string(&tar).unwrap_or_default(), "updated\n");
    finish(child, &root);
}

#[test]
fn auto_refuses_mutating_workaround_after_rejection_in_same_turn() {
    use serde_json::json;
    let _journey = process_journey_custody();
    let root = root("auto-reject-sticky");
    prepare(&root, 200_000);
    let target = root.join("keep.txt");
    fs::write(&target, "original\n").unwrap_or_else(|e| panic!("{e}"));
    let del =
        json!({"operations":[{"op":"delete","path":"keep.txt","before_sha256":hash(&target)}]});
    let edit = json!({"path":"keep.txt","old_text":"original","new_text":""});
    let provider = ProviderFixture::start(vec![
        input("c_del", "patch", del),
        input("c_edit", "edit", edit),
        Script::Success,
    ]);
    let mut child = spawn(&root, provider.address);
    let addr = await_ready(&root, &mut child);
    let ses = create(addr);
    select(addr, &ses, "author");
    let run = auto(&root, &ses, "--auto");
    let after = fs::read_to_string(&target).unwrap_or_default();
    finish(child, &root);
    assert_eq!(run.code, Some(4), "{}", run.stderr);
    assert_eq!(after, "original\n", "{}", run.stderr);
    assert!(
        run.stderr
            .contains("earlier permission request in this turn was rejected"),
        "{}",
        run.stderr
    );
}

#[cfg(unix)]
#[test]
fn same_response_edits_and_checks_follow_file_dependencies(
) -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json as value;
    use skill_activation::{tool_call, tool_call_frames as frame};
    let _journey = process_journey_custody();
    let root = root("ordered-checks");
    prepare(&root, 200_000);
    unattended(&root);
    let workspace = tempfile::tempdir()?;
    fs::write(workspace.path().join("source.txt"), "original")?;
    let config = root.join("grapt.jsonc");
    let mut settings: serde_json::Value = serde_json::from_slice(&fs::read(&config)?)?;
    let delay = "import json,sys,time; v=json.load(sys.stdin); time.sleep(0.4 if v['tool_use_id'] in ('call_first','call_write') else 0)";
    settings["hook_commands"] = value!({"delay":{"command":[lifecycle_hooks::python()?,"-I","-c",delay],"timeout_ms":10000}});
    settings["hooks"] = value!({"PreToolUse":["delay"]});
    fs::write(config, serde_json::to_vec(&settings)?)?;
    let edit = |id, path: &str, old: &str, new: &str| {
        let args = value!({"path":path,"old_text":old,"new_text":new});
        frame(id, "edit", args)
    };
    let generate = "sleep 0.3 && printf generated > generated.txt && printf built > out.txt";
    let new_file = value!({"path":"new.rs","content":"initial"});
    let calls = edit("call_first", "source.txt", "original", "edited")
        + &frame("call_cat", "shell", value!({"command":"cat source.txt"}))
        + &frame("call_read", "read", value!({"path":"source.txt"}))
        + &frame("call_generate", "shell", value!({"command":generate}))
        + &frame("call_generated", "read", value!({"path":"out.txt"}))
        + &edit("call_edit", "generated.txt", "generated", "verified")
        + &frame("call_write", "write", new_file)
        + &edit("call_update", "new.rs", "initial", "revised")
        + &edit("call_miss", "source.txt", "absent", "wrong")
        + &tool_call(
            "call_final",
            "shell",
            value!({"command":"cat generated.txt"}),
        );
    let provider = ProviderFixture::start(vec![Script::Raw(calls), Script::Success]);
    let mut child = spawn(&root, provider.address);
    let address = await_ready(&root, &mut child);
    let session = create_in(address, workspace.path());
    finish_prompt(prompt(address, &session));
    permission_residuals::wait_session_idle(address, &session);
    for (call, expected) in [
        ("call_cat", "edited"),
        ("call_read", "edited"),
        ("call_generated", "built"),
        ("call_final", "verified"),
    ] {
        let result = output(&provider, call);
        assert!(result.contains(expected), "{call}: {result}");
    }
    for (file, expected) in [("new.rs", "revised"), ("generated.txt", "verified")] {
        assert_eq!(fs::read_to_string(workspace.path().join(file))?, expected);
    }
    finish(child, &root);
    Ok(())
}

#[test]
fn rejecting_nested_write_leaves_no_directories() {
    let _journey = process_journey_custody();
    let root = root("reject-write-parents");
    prepare(&root, 200_000);
    profile(&root, "author");
    let provider = ProviderFixture::start(vec![
        input(
            "call_nested",
            "write",
            serde_json::json!({"path":"missing/inner/grapt.json","content":"{}"}),
        ),
        Script::Success,
    ]);
    let (child, address, _approver, session) = start_attached(&root, &provider);
    let running = prompt(address, &session);
    let ask = pending(address, &session, "call_nested");
    assert!(!root.join("missing").exists());
    reply(address, &session, &ask, "reject");
    finish_prompt(running);
    permission_residuals::wait_session_idle(address, &session);
    assert!(!root.join("missing").exists());
    finish(child, &root);
}
