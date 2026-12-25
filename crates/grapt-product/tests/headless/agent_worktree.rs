//! Child placement through the real spawn tool and subsequent file tools.
use super::*;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
        .current_dir(root)
        .args([
            "-c",
            if cfg!(windows) {
                "core.hooksPath=NUL"
            } else {
                "core.hooksPath=/dev/null"
            },
        ])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("fixture Git failed: {error}"));
    assert!(
        output.status.success(),
        "fixture Git refused: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const PARENT_READ_PROMPT: &str = "PARENT_READ_INPUT";

fn prompt_with(address: SocketAddr, session: &str, text: &str) {
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        &serde_json::json!({"text": text}).to_string(),
    );
}

/// A credential beside the child's checkout, in the profile that holds both.
static SIBLING: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
const SECRET: &str = "fixture-profile-secret";

fn worktree_script(body: &str) -> Script {
    let request: serde_json::Value = serde_json::from_str(body)
        .unwrap_or_else(|error| panic!("invalid provider request: {error}"));
    let input = request["input"]
        .as_array()
        .unwrap_or_else(|| panic!("provider request omitted input"));
    let has_user = |needle: &str| {
        input
            .iter()
            .any(|item| item["role"] == "user" && item["content"].to_string().contains(needle))
    };
    let child = has_user("WORKTREE_CHILD_INPUT");
    let done = |call: &str| {
        input
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["call_id"] == call)
    };
    let sibling = SIBLING.get().unwrap_or_else(|| panic!("sibling unset"));
    let step = |call, tool, arguments| Script::ToolInput {
        call,
        tool,
        arguments,
    };
    if !child {
        if has_user(PARENT_READ_PROMPT) && !done("call_parent_read") {
            Script::ToolRead {
                call: "call_parent_read",
                path: "file.txt",
            }
        } else {
            Script::Success
        }
    } else if !done("call_child_read") {
        Script::ToolRead {
            call: "call_child_read",
            path: "file.txt",
        }
    } else if !done("call_child_profile") {
        let arguments = serde_json::json!({"path":sibling});
        step("call_child_profile", "read", arguments)
    } else if !done("call_child_grep") {
        let arguments = serde_json::json!({"path":sibling.parent(),"pattern":"fixture"});
        step("call_child_grep", "grep", arguments)
    } else {
        Script::Success
    }
}

#[test]
fn spawned_worktree_uses_committed_nested_cwd_and_parent_keeps_dirty_files() {
    let _journey = process_journey_custody();
    let root = root("agent-worktree");
    prepare(&root, 200_000);
    attended(&root);
    let source = dirty_repository(&root);
    let sibling = SIBLING.get_or_init(|| root.join("sibling.credential"));
    fs::write(sibling, SECRET).unwrap_or_else(|error| panic!("{error}"));
    // Reserve 6 dynamic slots after spawn: 1 parent post-spawn, 4 child steps,
    // and 1 idle-parent wake when the child completes after the parent settled.
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_spawn",
            tool: "spawn_agent",
            arguments: serde_json::json!({"task_name":"inspect", "message":"WORKTREE_CHILD_INPUT", "worktree":true}),
        },
        Script::ForRequest(worktree_script),
        Script::ForRequest(worktree_script),
        Script::ForRequest(worktree_script),
        Script::ForRequest(worktree_script),
        Script::ForRequest(worktree_script),
        Script::ForRequest(worktree_script),
    ]);
    let mut process = spawn(&root, provider.address);
    let address = await_ready(&root, &mut process);
    let _approver = approval::Attachment::open(address, "*");
    let created = json(
        address,
        "POST",
        "/api/session",
        &serde_json::json!({"location":{"directory":source.join("nested")}}).to_string(),
    );
    let parent = created["data"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("session missing: {created}"));
    let parent_owned = parent.to_owned();
    let pending_prompt =
        thread::spawn(move || prompt_with(address, &parent_owned, "inspect the workspace"));
    let ask = permission_boundaries::pending(address, parent, "call_spawn");
    assert!(
        !root.join("worktrees").exists(),
        "checkout created before permission"
    );
    permission_boundaries::reply(address, parent, &ask, "once");
    pending_prompt
        .join()
        .unwrap_or_else(|_| panic!("spawn prompt failed"));
    permission_residuals::wait_session_idle(address, parent);
    let output = permission_boundaries::output(&provider, "call_spawn");
    let result: serde_json::Value = serde_json::from_str(&output)
        .unwrap_or_else(|error| panic!("invalid spawn result: {error}: {output}"));
    let child = result["agent_id"]
        .as_str()
        .unwrap_or_else(|| panic!("child omitted: {result}"));
    permission_residuals::wait_session_idle(address, child);
    // Child completion can wake the idle parent in a turn of its own; wait for
    // settlement and delivery before submitting the parent's follow-up prompt.
    agent_control::settled(&root, child, 1);
    agent_control::reported(&root, child);
    permission_residuals::wait_session_idle(address, parent);
    assert_checkout_placement(&root, &result);
    let record = json(address, "GET", &format!("/api/session/{child}"), "");
    assert_eq!(record["data"]["location"]["directory"], result["directory"]);
    assert_eq!(record["data"]["parentID"], parent);
    // A child accepts exactly one prompt; its initial execution already read
    // the relative file. The parent then reads the same relative path.
    assert!(permission_boundaries::output(&provider, "call_child_read")
        .contains("committed child content"));
    for call in ["call_child_profile", "call_child_grep"] {
        let refused = permission_boundaries::output(&provider, call);
        assert!(refused.contains("inside Grapt's profile"), "{refused}");
    }
    assert!(!locked(&provider.bodies).concat().contains(SECRET));
    provider.append(vec![
        Script::ForRequest(worktree_script),
        Script::ForRequest(worktree_script),
    ]);
    prompt_with(address, parent, PARENT_READ_PROMPT);
    permission_residuals::wait_session_idle(address, parent);
    assert!(permission_boundaries::output(&provider, "call_parent_read")
        .contains("dirty parent content"));
    for session in [parent, child] {
        assert_history_completed(address, session);
    }
    assert_eq!(
        fs::read_to_string(source.join("nested/file.txt"))
            .unwrap_or_else(|error| panic!("{error}")),
        "dirty parent content"
    );
    process.stop_after_witness(&root);
    drop(process);
    process_fixture::cleanup(&root);
}

/// A repository whose committed `nested/file.txt` differs from its dirty
/// working copy.
fn dirty_repository(root: &Path) -> PathBuf {
    let source = root.join("repository");
    fs::create_dir(&source).unwrap_or_else(|error| panic!("{error}"));
    git(&source, &["init", "--quiet"]);
    fs::create_dir(source.join("nested")).unwrap_or_else(|error| panic!("{error}"));
    fs::write(source.join("nested/file.txt"), "committed child content")
        .unwrap_or_else(|error| panic!("{error}"));
    git(&source, &["add", "nested/file.txt"]);
    git(
        &source,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "initial",
        ],
    );
    fs::write(source.join("nested/file.txt"), "dirty parent content")
        .unwrap_or_else(|error| panic!("{error}"));
    source
}

/// The child runs in the nested directory of a linked checkout under the
/// product's worktree root.
fn assert_checkout_placement(root: &Path, result: &serde_json::Value) {
    let directory = PathBuf::from(
        result["directory"]
            .as_str()
            .unwrap_or_else(|| panic!("placement omitted: {result}")),
    );
    assert!(directory.ends_with("nested"));
    assert!(fs::canonicalize(&directory)
        .unwrap_or_else(|error| panic!("{error}"))
        .starts_with(
            fs::canonicalize(root.join("worktrees")).unwrap_or_else(|error| panic!("{error}"))
        ));
    assert!(directory
        .parent()
        .unwrap_or_else(|| panic!("checkout root missing"))
        .join(".git")
        .is_file());
}

/// The Session's history completed without an execution failure.
fn assert_history_completed(address: SocketAddr, session: &str) {
    let history = json(
        address,
        "GET",
        &format!("/api/session/{session}/message"),
        "",
    );
    let rows = history["data"]
        .as_array()
        .unwrap_or_else(|| panic!("session history missing: {history}"));
    assert!(rows
        .iter()
        .all(|row| row["metadata"]["executionFailure"] != true));
    assert!(history
        .to_string()
        .contains("Hello from the live provider."));
}
