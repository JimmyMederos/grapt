use super::*;
use serde_json::{json, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const S1_WRITE_INDEX: &str = "call_mem_write_index";
const S1_WRITE_TOPIC: &str = "call_mem_write_topic";
const S2_SEARCH_TOPIC: &str = "call_mem_search_topic";
const S2_SEARCH_USER: &str = "call_mem_search_user";
const S2_SEARCH_ASSISTANT: &str = "call_mem_search_assistant";
const S3_LIST: &str = "call_mem_other_list";
const S3_SEARCH: &str = "call_mem_other_search";
const S4_PLAN_LIST: &str = "call_mem_plan_list";
const S4_PLAN_READ: &str = "call_mem_plan_read";
const S4_PLAN_SEARCH: &str = "call_mem_plan_search";
const S4_PLAN_WRITE: &str = "call_mem_plan_write";
const S4_PLAN_DELETE: &str = "call_mem_plan_delete";
const S5_AUTHOR_LIST: &str = "call_mem_author_list";
const S5_AUTHOR_WRITE: &str = "call_mem_author_write";
const S6_PLAN_AGENT_READ: &str = "call_mem_plan_agent_read";
const S6_PLAN_AGENT_WRITE: &str = "call_mem_plan_agent_write";
const S6_PLAN_AGENT_DELETE: &str = "call_mem_plan_agent_delete";

fn journey_scripts() -> Vec<Script> {
    vec![
        // Session 1 (bypass): write MEMORY and topic `arch`, then reply.
        tool(
            S1_WRITE_INDEX,
            "memory",
            json!({
                "action": "write",
                "name": "MEMORY",
                "content": "# Project Index\nRun cargo nextest for fast checks.\n"
            }),
        ),
        tool(
            S1_WRITE_TOPIC,
            "memory",
            json!({
                "action": "write",
                "name": "arch",
                "content": "Memory lives outside the git repository checkout.\n"
            }),
        ),
        Script::SuccessText("Recorded CEDAR_REPLY_MARKER_772 for workspace one."),
        // Session 2 (same workspace, after service restart): search topic, user text, assistant text.
        tool(
            S2_SEARCH_TOPIC,
            "memory",
            json!({"action": "search", "query": "outside the git repository"}),
        ),
        tool(
            S2_SEARCH_USER,
            "memory",
            json!({"action": "search", "query": "QUARTZ_991"}),
        ),
        tool(
            S2_SEARCH_ASSISTANT,
            "memory",
            json!({"action": "search", "query": "CEDAR_REPLY_MARKER_772"}),
        ),
        Script::SuccessText("Session two recall complete."),
        // Session 3 (different workspace): list and search must see zero entries.
        tool(S3_LIST, "memory", json!({"action": "list"})),
        tool(
            S3_SEARCH,
            "memory",
            json!({"action": "search", "query": "QUARTZ_991"}),
        ),
        Script::SuccessText("Workspace isolation verified."),
        // Session 4 (/plan mode on workspace 1): read-only actions allowed, mutations refused.
        tool(S4_PLAN_LIST, "memory", json!({"action": "list"})),
        tool(
            S4_PLAN_READ,
            "memory",
            json!({"action": "read", "name": "arch"}),
        ),
        tool(
            S4_PLAN_SEARCH,
            "memory",
            json!({"action": "search", "query": "QUARTZ_991"}),
        ),
        tool(
            S4_PLAN_WRITE,
            "memory",
            json!({"action": "write", "name": "blocked", "content": "must not persist"}),
        ),
        tool(
            S4_PLAN_DELETE,
            "memory",
            json!({"action": "delete", "name": "arch"}),
        ),
        Script::SuccessText("Plan mode enforcement verified."),
        // Session 5 (author preset, headless without approver): read allowed, write must ask.
        tool(S5_AUTHOR_LIST, "memory", json!({"action": "list"})),
        tool(
            S5_AUTHOR_WRITE,
            "memory",
            json!({"action": "write", "name": "unapproved", "content": "must ask first"}),
        ),
        Script::SuccessText("Author ask boundary verified."),
        // Session 6 (plan agent outside SessionMode::Plan under bypass): read allowed, write/delete denied.
        tool(
            S6_PLAN_AGENT_READ,
            "memory",
            json!({"action": "read", "name": "arch"}),
        ),
        tool(
            S6_PLAN_AGENT_WRITE,
            "memory",
            json!({"action": "write", "name": "plan_agent_blocked", "content": "must deny"}),
        ),
        tool(
            S6_PLAN_AGENT_DELETE,
            "memory",
            json!({"action": "delete", "name": "arch"}),
        ),
        Script::SuccessText("Plan agent bypass floor verified."),
    ]
}

#[test]
fn memory_persists_across_restart_recalls_workspace_sessions_and_respects_plan_mode() -> TestResult
{
    let _custody = process_journey_custody();
    let base = tempfile::tempdir()?;
    let fixture = process_fixture::SiblingWorkspace::prepare(&base.path().join("mem"), 60_000);
    let other_workspace = base.path().join("other-workspace");
    fs::create_dir_all(&other_workspace)?;

    let provider = ProviderFixture::start(journey_scripts());
    let binary = shipped_cli::cli_binary();

    // Start service #1 and run Session 1 with explicit bypass for unattended writes.
    let mut service_one = fixture.spawn_controlled_with(provider.address, &[]);
    let address_one = await_ready(&fixture.service, &mut service_one);
    let session_1 = create_session(address_one, &fixture.workspace, Some("bypass"))?;
    run_prompt(
        &binary,
        &fixture.service,
        &fixture.workspace,
        &session_1,
        &[],
        "Remember ORBIT_DECISION_QUARTZ_991 and save project notes.",
    )?;
    permission_residuals::wait_session_idle(address_one, &session_1);
    assert_session_one_prefix_stable(&provider, &fixture.workspace);
    assert_cli_twin_path_sees_product_writes(&binary, &fixture.service, &fixture.workspace)?;

    // Restart service to prove persistence across service restarts.
    service_one.stop_after_witness(&fixture.service);
    let mut service_two = fixture.spawn_controlled_with(provider.address, &[]);
    let address_two = await_ready(&fixture.service, &mut service_two);

    let session_2 = create_session(address_two, &fixture.workspace, None)?;
    run_prompt(
        &binary,
        &fixture.service,
        &fixture.workspace,
        &session_2,
        &[],
        "Recall prior notes and conversations.",
    )?;
    permission_residuals::wait_session_idle(address_two, &session_2);

    let session_3 = create_session(address_two, &other_workspace, None)?;
    run_prompt(
        &binary,
        &fixture.service,
        &other_workspace,
        &session_3,
        &[],
        "Check memory isolation.",
    )?;
    permission_residuals::wait_session_idle(address_two, &session_3);

    let session_4 = create_session(address_two, &fixture.workspace, None)?;
    run_prompt(
        &binary,
        &fixture.service,
        &fixture.workspace,
        &session_4,
        &["--mode", "plan"],
        "Inspect memory in plan mode.",
    )?;
    permission_residuals::wait_session_idle(address_two, &session_4);

    let session_5 = create_session(address_two, &fixture.workspace, Some("author"))?;
    run_prompt(
        &binary,
        &fixture.service,
        &fixture.workspace,
        &session_5,
        &[],
        "Try writing memory under author preset.",
    )?;
    permission_residuals::wait_session_idle(address_two, &session_5);

    let session_6 = create_session(address_two, &fixture.workspace, Some("bypass"))?;
    select_agent(address_two, &session_6, "plan")?;
    run_prompt(
        &binary,
        &fixture.service,
        &fixture.workspace,
        &session_6,
        &[],
        "Try plan agent memory mutation under bypass.",
    )?;
    permission_residuals::wait_session_idle(address_two, &session_6);

    let bodies = locked(&provider.bodies);
    assert_eq!(bodies.len(), 23, "expected 23 provider requests total");
    assert_session_two_recall(&bodies, &session_1)?;
    assert_session_three_isolation(&bodies)?;
    assert_session_four_plan_mode(&bodies, &fixture.service, &session_4)?;
    assert_author_and_plan_agent_boundaries(&bodies, &fixture.service, &fixture.workspace)?;

    service_two.stop_after_witness(&fixture.service);
    Ok(())
}

fn assert_cli_twin_path_sees_product_writes(
    binary: &Path,
    service: &Path,
    workspace: &Path,
) -> TestResult {
    let output = Command::new(binary)
        .args(["memory", "list", "--service"])
        .arg(service)
        .arg("--project")
        .arg(workspace)
        .arg("--json")
        .output()?;
    assert!(
        output.status.success(),
        "grapt memory list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listed: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(listed["service_root"], service.display().to_string());
    let files = listed["files"].as_array().ok_or("missing files array")?;
    assert_eq!(files.len(), 2, "expected MEMORY and arch in CLI list");
    assert_eq!(files[0]["name"], "MEMORY");
    assert_eq!(files[1]["name"], "arch");
    Ok(())
}

fn assert_session_one_prefix_stable(provider: &ProviderFixture, workspace: &Path) {
    let bodies = locked(&provider.bodies);
    assert_eq!(
        bodies.len(),
        3,
        "session 1 should issue 3 provider requests"
    );
    for (idx, body) in bodies.iter().enumerate() {
        assert!(
            !body.contains("core/project-memory"),
            "session 1 request {idx} mutated system prefix with project memory"
        );
    }
    assert!(!workspace.join("MEMORY.md").exists());
}

fn assert_session_two_recall(bodies: &[String], session_1: &str) -> TestResult {
    let s2_first = &bodies[3];
    assert!(s2_first.contains("core/project-memory"));
    assert!(s2_first.contains("does not grant permissions"));
    assert!(s2_first.contains("Run cargo nextest for fast checks."));

    let s2_last: Value = serde_json::from_str(&bodies[6])?;
    let topic_out = call_output(&s2_last, S2_SEARCH_TOPIC)?;
    assert!(
        topic_out.contains("arch") && topic_out.contains("outside the git repository"),
        "{topic_out}"
    );
    let user_out = call_output(&s2_last, S2_SEARCH_USER)?;
    assert!(
        user_out.contains(session_1) && user_out.contains("ORBIT_DECISION_QUARTZ_991"),
        "{user_out}"
    );
    let assistant_out = call_output(&s2_last, S2_SEARCH_ASSISTANT)?;
    assert!(
        assistant_out.contains(session_1) && assistant_out.contains("CEDAR_REPLY_MARKER_772"),
        "{assistant_out}"
    );
    Ok(())
}

fn assert_session_three_isolation(bodies: &[String]) -> TestResult {
    assert!(!bodies[7].contains("core/project-memory"));
    let s3_last: Value = serde_json::from_str(&bodies[9])?;
    let s3_list_out: Value = serde_json::from_str(call_output(&s3_last, S3_LIST)?)?;
    assert_eq!(s3_list_out["files"].as_array().map(Vec::len), Some(0));
    let s3_search_out: Value = serde_json::from_str(call_output(&s3_last, S3_SEARCH)?)?;
    assert_eq!(s3_search_out["hits"].as_array().map(Vec::len), Some(0));
    Ok(())
}

fn assert_session_four_plan_mode(bodies: &[String], service: &Path, session_4: &str) -> TestResult {
    let s4_last: Value = serde_json::from_str(&bodies[15])?;
    assert!(call_output(&s4_last, S4_PLAN_LIST)?.contains("MEMORY"));
    assert!(call_output(&s4_last, S4_PLAN_READ)?.contains("outside the git repository"));
    assert!(call_output(&s4_last, S4_PLAN_SEARCH)?.contains("ORBIT_DECISION_QUARTZ_991"));
    assert!(call_output(&s4_last, S4_PLAN_WRITE)?.contains("wait for explicit approval"));
    assert!(call_output(&s4_last, S4_PLAN_DELETE)?.contains("wait for explicit approval"));

    let db = rusqlite::Connection::open_with_flags(
        service.join("database.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let refused: i64 = db.query_row(
        "SELECT count(*) FROM event
         WHERE aggregate_id = ?1 AND type = 'session.tool.terminal.1'
           AND json_extract(data, '$.call') IN (?2, ?3)
           AND json_extract(data, '$.outcome.reason') = 'plan-mode'",
        rusqlite::params![session_4, S4_PLAN_WRITE, S4_PLAN_DELETE],
        |row| row.get(0),
    )?;
    assert_eq!(refused, 2, "plan mode must refuse memory write and delete");
    Ok(())
}

fn assert_author_and_plan_agent_boundaries(
    bodies: &[String],
    service: &Path,
    workspace: &Path,
) -> TestResult {
    // Session 5 (author): indices 16, 17, 18
    let s5_last: Value = serde_json::from_str(&bodies[18])?;
    assert!(call_output(&s5_last, S5_AUTHOR_LIST)?.contains("MEMORY"));
    let s5_write = call_output(&s5_last, S5_AUTHOR_WRITE)?;
    assert!(
        s5_write.contains("approval unavailable"),
        "expected author preset to ask on memory.write, got: {s5_write}"
    );

    // Session 6 (plan agent under bypass): indices 19, 20, 21, 22
    let s6_last: Value = serde_json::from_str(&bodies[22])?;
    assert!(call_output(&s6_last, S6_PLAN_AGENT_READ)?.contains("outside the git repository"));
    assert!(call_output(&s6_last, S6_PLAN_AGENT_WRITE)?.contains("denied"));
    assert!(call_output(&s6_last, S6_PLAN_AGENT_DELETE)?.contains("denied"));

    // Verify no unauthorized mutations persisted and `arch` survived.
    let store = grapt_service::memory::MemoryStore::open(service, workspace)?;
    let names: Vec<String> = store.list()?.into_iter().map(|e| e.name).collect();
    assert_eq!(names, vec!["MEMORY", "arch"]);
    Ok(())
}

fn tool(call: &'static str, tool: &'static str, arguments: Value) -> Script {
    Script::ToolInput {
        call,
        tool,
        arguments,
    }
}

fn create_session(
    address: SocketAddr,
    workspace: &Path,
    preset: Option<&str>,
) -> TestResult<String> {
    let created = json(
        address,
        "POST",
        "/api/session",
        &json!({"location": {"directory": workspace}}).to_string(),
    );
    let session = created["data"]["id"]
        .as_str()
        .ok_or_else(|| format!("missing session id: {created}"))?
        .to_owned();
    if let Some(preset) = preset {
        let status = request(
            address,
            "POST",
            &format!("/api/session/{session}/preset"),
            &json!({"preset": preset}).to_string(),
        )
        .0;
        assert_eq!(status, 204, "preset selection failed for {preset}");
    }
    Ok(session)
}

fn select_agent(address: SocketAddr, session: &str, agent: &str) -> TestResult {
    let status = request(
        address,
        "POST",
        &format!("/api/session/{session}/agent"),
        &json!({"agent": agent}).to_string(),
    )
    .0;
    assert_eq!(status, 204, "agent selection failed for {agent}");
    Ok(())
}

fn run_prompt(
    binary: &Path,
    service: &Path,
    workspace: &Path,
    session: &str,
    flags: &[&str],
    prompt: &str,
) -> TestResult {
    let output = Command::new(binary)
        .args(["run", "--service"])
        .arg(service)
        .args(["--session", session])
        .args(flags)
        .arg(prompt)
        .current_dir(workspace)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn call_output<'a>(request: &'a Value, call_id: &str) -> TestResult<&'a str> {
    request["input"]
        .as_array()
        .ok_or("missing request input items")?
        .iter()
        .find_map(|item| {
            (item["call_id"] == call_id && item["type"] == "function_call_output")
                .then(|| item["output"].as_str())
                .flatten()
        })
        .ok_or_else(|| format!("missing output for call {call_id}").into())
}
