use super::*;
use process_fixture::scenario_lifetime::Scenario;

/// Wait for the subagent authority ask, answer it ONCE, and hand it back.
///
/// Every witness in this file needs the same three steps, and each had its own
/// copy: a bounded poll for the ask, its id, and a `once` reply asserted 204.
/// Seven copies of a twenty-line preamble is not seven witnesses of anything —
/// it is one act, and a change to how an ask is answered had seven places to
/// miss. The row is returned because the first witness also asserts what the
/// ask SAYS, which is its own claim and stays where it is made.
///
/// It answers `once` deliberately. A subagent call is an authority decision
/// like any other tool's, and a witness that saved the decision for the session
/// would stop exercising the ask on its second call.
pub(crate) fn approve_the_subagent_ask(address: SocketAddr, session_id: &str) -> serde_json::Value {
    let list_path = format!("/api/session/{session_id}/permission");
    let wait = PollDeadline::new();
    let permission = wait
        .poll(Duration::from_millis(10), || {
            let listed = json(address, "GET", &list_path, "");
            listed["data"]
                .as_array()
                .and_then(|rows| rows.first())
                .cloned()
        })
        .unwrap_or_else(|| panic!("the subagent permission ask was never displayed"));
    let permission_id = permission["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the subagent permission carried no id"));
    let reply_path = format!("/api/session/{session_id}/permission/{permission_id}/reply");
    let (reply_status, _) = request(address, "POST", &reply_path, r#"{"reply":"once"}"#);
    assert_eq!(reply_status, 204, "the subagent ask must settle");
    permission
}

/// The real parent -> tool -> child -> result path, against the loopback
/// provider.
///
/// This is the witness that in-process coverage could not give. The subagent
/// tool is only reachable through the PRODUCTION composition, and `run_child`
/// needs a `SealedPrincipal`, whose constructor is crate-private to `grapt-api`
/// by design. Here the product is the real binary serving real authenticated
/// requests, so authority is minted at the admission boundary exactly as it is
/// in production — nothing fabricates a principal and no seal is exposed.
///
/// Three scripted provider turns, in order: the parent asks for a subagent, the
/// CHILD's own turn is answered, and the parent then finishes with the tool
/// result in hand. The child really runs; its answer is not mocked.
#[test]
fn a_subagent_tool_call_runs_a_real_child_and_returns_its_answer() {
    let _journey = process_journey_custody();
    let root = root("subagent-child");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 8_000);
    attended(&root);
    let provider = ProviderFixture::start(vec![
        Script::ToolSubagent {
            call: "call_subagent_once",
            task: "summarise the repository",
        },
        // The child's turn.
        Script::Success,
        // The parent, continuing once the tool result is back.
        Script::Success,
    ]);
    let (address, scenario) = Scenario::spawn(&root, provider.address);
    // Start the real parent/child journey after the old eight-second window.
    // No HTTP request is in flight during this lifetime witness.
    thread::sleep(Duration::from_secs(9));
    let _approver = approval::Attachment::open(address, "*");

    let session = json(address, "POST", "/api/session", "{}");
    let session_id = session["data"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("session response carried no id"))
        .to_owned();
    let prompt_path = format!("/api/session/{session_id}/prompt");
    let prompt_address = address;
    let prompt = thread::spawn(move || {
        request(
            prompt_address,
            "POST",
            &prompt_path,
            r#"{"id":"msg_subagent_once","text":"delegate this","delivery":"queue","resume":true}"#,
        )
    });

    // The subagent call is an authority decision like any other tool. It is
    // approved here rather than bypassed: a child launched without one would
    // prove the tool runs, not that it runs under the authority it claims.
    let permission = approve_the_subagent_ask(address, &session_id);
    assert_eq!(permission["action"], "subagent");
    assert_eq!(permission["source"]["type"], "tool");
    assert_eq!(permission["source"]["callID"], "call_subagent_once");

    let (prompt_status, prompt_body) = prompt
        .join()
        .unwrap_or_else(|_| panic!("the subagent prompt thread panicked"));
    assert_eq!(
        prompt_status,
        200,
        "the subagent prompt failed: {}",
        String::from_utf8_lossy(&prompt_body)
    );
    permission_residuals::wait_session_idle(address, &session_id);

    assert_child_and_parent_transcripts(address, session_id);
    scenario.finish();
}

/// An unattended profile whose model has a bundled USD price.
fn priced(root: &Path, model: &str) -> Result<(), Box<dyn std::error::Error>> {
    prepare(root, 8_000);
    unattended(root);
    configure_provider_route(root, "openai-responses")?;
    for name in ["grapt.jsonc", "model-catalog.json", "account-models.json"] {
        let path = root.join(name);
        let config = fs::read_to_string(&path)?.replace("gpt-live", model);
        fs::write(path, config)?;
    }
    Ok(())
}

fn budgeted_run(
    root: &Path,
    limit: &str,
    prompt: &str,
) -> Result<cli_continuity::CliRun, Box<dyn std::error::Error>> {
    let service = root.to_str().ok_or("fixture service path is not UTF-8")?;
    let budget = ["--jsonl", "--max-budget-usd", limit, prompt];
    Ok(cli_continuity::cli(
        root,
        &[&["run", "--service", service][..], &budget].concat(),
    ))
}

/// A rate limit before any output bills nothing and is retried. One after a
/// hidden reasoning item may have been billed, so it ends the run.
#[test]
fn a_rate_limit_under_a_usd_cap_is_retried_only_before_generation(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let stream =
        |events: [&str; 2]| Script::Raw(events.map(|event| format!("data: {event}\n\n")).concat());
    let refused = Script::Refused {
        status: 429,
        body: r#"{"error":{"type":"rate_limit_exceeded"}}"#,
    };
    let hidden = stream([
        r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning"}}"#,
        r#"{"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded"}}}"#,
    ]);
    for (label, limited, calls) in [("refused", refused, 2), ("hidden", hidden, 1)] {
        let root = root(&format!("budget-rate-limit-{label}"));
        let _cleanup = terminal_coordination::RootCleanup(root.clone());
        priced(&root, "gpt-5.6")?;
        let answer = stream([
            r#"{"type":"response.output_text.delta","delta":"Recovered answer."}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}}}"#,
        ]);
        let provider = ProviderFixture::start(vec![limited, answer]);
        let (_address, scenario) = Scenario::spawn(&root, provider.address);
        let run = budgeted_run(&root, "1", "Answer once")?;
        let answered = run.code == Some(0) && run.stdout.contains("Recovered answer.");
        assert_eq!(answered, calls == 2, "{}\n{}", run.stderr, run.stdout);
        assert_eq!(provider.calls.load(Ordering::SeqCst), calls);
        scenario.finish();
    }
    Ok(())
}

#[test]
fn a_child_call_cost_counts_against_the_parent_cap() -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::{json, Value};

    let _journey = process_journey_custody();
    let root = root("subagent-budget");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    priced(&root, "gpt-5.6")?;
    let usage = json!({"type":"response.completed","response":{"usage":{
        "input_tokens":1000,"output_tokens":20,"total_tokens":1020,
        "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}
    }}});
    let stream = |mut events: Vec<Value>| {
        events.push(usage.clone());
        Script::RawChunks(
            events
                .into_iter()
                .map(|event| format!("data: {event}\n\n").into_bytes())
                .collect(),
        )
    };
    let provider = ProviderFixture::start(vec![
        stream(vec![
            json!({"type":"response.output_item.added","item":{"type":"function_call","id":"item_budget","call_id":"call_budget","name":"subagent"}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"item_budget","delta":r#"{"task":"Budget child"}"#}),
            json!({"type":"response.function_call_arguments.done","item_id":"item_budget"}),
        ]),
        stream(vec![
            json!({"type":"response.output_text.delta","delta":"Child answer."}),
        ]),
    ]);
    let (_address, scenario) = Scenario::spawn(&root, provider.address);
    let run = budgeted_run(&root, "0.006", "Budget parent")?;
    assert_ne!(run.code, Some(0));
    let outcome: Value = serde_json::from_str(run.stdout.lines().next_back().ok_or(&*run.stderr)?)?;
    assert_eq!(outcome["type"], "budget_exceeded", "{}", run.stderr);
    assert!(outcome["message"].to_string().contains("$0.0088"));
    let requests = locked(&provider.bodies);
    assert_eq!(requests.len(), 2, "{requests:?}");
    let child = requests.get(1).ok_or("missing child request")?;
    assert!(child.contains("Budget child"), "{child}");
    drop(requests);
    scenario.finish();
    Ok(())
}

/// A key read from a variable whose name does not say it holds one.
const GATEWAY_AUTH: &str = "corp-4417-aa-gateway";

/// Every provider answer of a run with two helpers, the second cut off.
fn two_helpers(notes: &Path) -> Vec<Script> {
    use serde_json::{json, Value};

    let stream = |input: u64, events: Vec<Value>| {
        let usage = json!({"type":"response.completed","response":{"usage":{
            "input_tokens":input,"output_tokens":20,"total_tokens":input + 20,
            "output_tokens_details":{"reasoning_tokens":0},
            "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}
        }}});
        Script::Raw(
            events
                .iter()
                .chain([&usage])
                .map(|event| format!("data: {event}\n\n"))
                .collect(),
        )
    };
    let text = |delta: &str| json!({"type":"response.output_text.delta","delta":delta});
    let call = |id: &str, tool: &str, arguments: Value| {
        vec![
            json!({"type":"response.output_item.added","item":{"type":"function_call","id":id,"call_id":id,"name":tool}}),
            json!({"type":"response.function_call_arguments.delta","item_id":id,"delta":arguments.to_string()}),
            json!({"type":"response.function_call_arguments.done","item_id":id}),
        ]
    };
    let mut worked = vec![text(&format!(
        "Partial finding: password=hunter2\nThe gateway took {GATEWAY_AUTH} once."
    ))];
    worked.extend(call("call_read", "read", json!({"path": notes})));
    vec![
        stream(
            1000,
            call("call_quick", "subagent", json!({"task":"Quick"})),
        ),
        stream(2000, vec![text("Quick answer.")]),
        stream(3000, call("call_slow", "subagent", json!({"task":"Slow"}))),
        stream(4000, worked),
        Script::TextThenStall,
        stream(5000, vec![text("Parent answer.")]),
    ]
}

/// The run's stream adds up to what the service accounts for each Session.
fn assert_run_usage(
    address: SocketAddr,
    run: &cli_continuity::CliRun,
    sessions: &[serde_json::Value],
) -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::Value;

    let parent = run.receipt()["session"].clone();
    let mut emitted = std::collections::BTreeSet::new();
    let mut order = Vec::new();
    let mut usage = std::collections::BTreeMap::<String, (f64, f64)>::new();
    for line in run.stdout.lines() {
        let record: Value = serde_json::from_str(line)?;
        let session = record.get("sessionID").unwrap_or(&parent);
        for row in record["data"].as_array().into_iter().flatten() {
            if row["type"] != "assistant" || row["time"]["completed"].is_null() {
                continue;
            }
            let new = emitted.insert(row["id"].to_string());
            assert!(new, "a step was emitted twice: {row}");
            assert_eq!(
                row["content"].as_array().is_some_and(Vec::is_empty),
                session != &parent,
                "{row}"
            );
            order.push(session.clone());
            let total = usage.entry(session.to_string()).or_default();
            total.0 += row["tokens"]["input"].as_f64().unwrap_or(0.0);
            total.1 += row["metadata"]["estimatedCost"]["usd"]
                .as_f64()
                .unwrap_or(0.0);
        }
    }
    assert_eq!(order.last(), Some(&parent), "the answer is not last");
    // Each Session's steps at the listed price, which is also what the service
    // accounts for it. The call that was cut off never reported usage; the
    // step its helper had already paid for still counts.
    for session in sessions {
        let id = session["id"].as_str().ok_or("session id")?;
        let session = &json(address, "GET", &format!("/api/session/{id}"), "")["data"];
        let (tokens, usd) = usage
            .get(&session["id"].to_string())
            .copied()
            .ok_or("a session is missing")?;
        let (input, steps, status) = match session["title"].as_str() {
            Some("Quick") => (2000.0, 1.0, "catalog-api-estimate"),
            Some("Slow") => (4000.0, 1.0, "catalog-api-subtotal"),
            _ => (9000.0, 3.0, "catalog-api-estimate"),
        };
        let listed = input * 2e-6 + steps * 20.0 * 1e-5;
        let accounted = session["cost"].as_f64().ok_or("cost")?;
        assert_eq!(tokens, input, "{session}\n{}", run.stdout);
        assert!((usd - listed).abs() < 1e-9, "{usd} is not {listed}");
        assert!((usd - accounted).abs() < 1e-9, "{usd} is not {accounted}");
        assert_eq!(session["costStatus"], status, "{session}");
    }
    Ok(())
}

/// The durable record of a helper stopped at its time limit names no user.
fn assert_time_limit_is_blamed(
    root: &Path,
    address: SocketAddr,
    slow: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let history = json(address, "GET", &format!("/api/session/{slow}/message"), "").to_string();
    assert!(history.contains("This answer was stopped at its time limit"));
    assert!(!history.contains("Step interrupted"), "{history}");
    let store = EventStore::open(&root.join("database.sqlite3"), "helper-time-limit")?;
    let (status, error): (String, String) = store.connection().query_row(
        "SELECT status, error FROM subagent_operation WHERE child_session_id = ?1",
        [slow],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(status, "failed");
    assert!(error.contains("time limit of 3 seconds"), "{error}");
    let causes: Vec<String> = store
        .connection()
        .prepare("SELECT data FROM event WHERE aggregate_id = ?1 AND (type LIKE 'session.execution.interrupted.%' OR type LIKE 'session.step.failed.%')")?
        .query_map([slow], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(causes.len(), 2, "{causes:?}");
    assert!(
        causes.iter().all(|cause| cause.contains("time-limit")),
        "{causes:?}"
    );
    Ok(())
}

/// Two helpers of one shipped CLI run: one answers, the other bills a step and
/// is then stopped at its time limit, mid-answer.
///
/// The parent must read why the second stopped and what it had written, the
/// record must blame the time limit and no user, and the run's own stream must
/// add up to what the service accounts for every Session, each step once.
#[test]
fn a_run_reports_its_helpers_work_and_usage_past_a_time_limit(
) -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::{json, Value};

    let _journey = process_journey_custody();
    let root = root("subagent-helper-usage");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    priced(&root, "gpt-6.1-sol")?;
    fs::write(root.join("notes.txt"), "noted")?;
    let path = root.join("model-catalog.json");
    let mut catalog: Value = serde_json::from_slice(&fs::read(&path)?)?;
    catalog["openai"]["models"]["gpt-6.1-sol"]["cost"] =
        json!({"input":2,"output":10,"cache_read":0.1,"cache_write":2.5});
    fs::write(path, serde_json::to_vec(&catalog)?)?;
    let path = root.join("grapt.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&path)?)?;
    config["provider"]["credential"] = json!("env:CORP_LLM_AUTH");
    fs::write(path, serde_json::to_vec(&config)?)?;
    let provider = ProviderFixture::start(two_helpers(&root.join("notes.txt")));
    let mut service = spawn_with(
        &root,
        provider.address,
        &[
            ("GRAPT_SUBAGENT_BUDGET_MS", "3000"),
            ("CORP_LLM_AUTH", GATEWAY_AUTH),
        ],
    );
    let address = await_ready(&root, &mut service);
    let run = cli_continuity::cli(
        &root,
        &[
            "run",
            "--service",
            root.to_str().ok_or("fixture service path is not UTF-8")?,
            "--jsonl",
            "Delegate twice",
        ],
    );
    assert_eq!(run.code, Some(0), "{}\n{}", run.stderr, run.stdout);
    let sessions = json(address, "GET", "/api/session", "");
    let sessions = sessions["data"].as_array().ok_or("sessions")?;
    assert_eq!(sessions.len(), 3, "{sessions:?}");
    assert_run_usage(address, &run, sessions)?;

    // What the parent was told about the helper that ran out of time.
    let requests = locked(&provider.bodies);
    let told = requests.last().ok_or("no parent request")?;
    let slow = sessions
        .iter()
        .find(|session| session["title"] == "Slow")
        .and_then(|row| row["id"].as_str().map(str::to_owned))
        .ok_or("slow helper")?;
    for expected in [
        "the helper was stopped at its time limit of 3 seconds; the user did not interrupt it",
        "Partial finding: [private]",
        "The gateway took [private] once.",
        "Streamed before the crash.",
        &slow,
    ] {
        assert!(told.contains(expected), "missing {expected:?}: {told}");
    }
    assert!(!told.contains("hunter2") && !told.contains("Interrupted"));
    assert!(!told.contains(GATEWAY_AUTH) && !run.stdout.contains(GATEWAY_AUTH));
    drop(requests);
    assert!(run
        .stdout
        .contains("stopped at its time limit of 3 seconds"));

    assert_time_limit_is_blamed(&root, address, &slow)?;
    service.kill()?;
    service.wait()?;
    Ok(())
}

/// A provider can quote a key of another account, which its own mask misses.
#[test]
fn a_background_helpers_recorded_failure_masks_the_workspaces_key(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("background-helper-mask");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 60_000);
    unattended(&root);
    provider_accounts::prepare_secondary_account(&root)?;
    let path = root.join("grapt.jsonc");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    config["provider"]["credential"] = serde_json::json!("env:CORP_LLM_AUTH");
    fs::write(path, serde_json::to_vec(&config)?)?;
    // The helper runs on the second account. It and its parent ask next, in
    // either order.
    let refused = || Script::Refused {
        status: 400,
        body: r#"{"error":{"type":"invalid_request_error","message":"The gateway refused corp-4417-aa-gateway twice"}}"#,
    };
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_spawn",
            tool: "spawn_agent",
            arguments: serde_json::json!({"task_name":"refused","message":"Go","fork_turns":"none"}),
        },
        refused(),
        refused(),
    ]);
    let key = [("CORP_LLM_AUTH", GATEWAY_AUTH)];
    let mut service = spawn_with(&root, provider.address, &key);
    let address = await_ready(&root, &mut service);
    let session = create(address);
    let (status, body) = request(
        address,
        "PUT",
        &format!("/api/session/{session}/subagent-model"),
        r#"{"model":{"providerID":"openrouter","id":"vendor-model-a"}}"#,
    );
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
    prompt(address, &session, "msg_background_mask", "Delegate");
    let recorded = || -> Result<String, Box<dyn std::error::Error>> {
        let store = EventStore::open(&root.join("database.sqlite3"), "background-mask")?;
        Ok(store.connection().query_row(
            "SELECT error FROM subagent_operation WHERE status = 'failed'",
            [],
            |row| row.get(0),
        )?)
    };
    PollDeadline::new().poll(Duration::from_millis(20), || recorded().ok());
    let error = recorded()?;
    assert!(error.contains("refused [private] twice"), "{error}");
    service.kill()?;
    service.wait()?;
    Ok(())
}

/// A refused spawn is told to the model without a key it was asked with.
#[test]
fn a_refused_spawn_masks_the_workspaces_key() -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("spawn-refusal-mask");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 60_000);
    unattended(&root);
    let path = root.join("grapt.jsonc");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    config["provider"]["credential"] = serde_json::json!("env:CORP_LLM_AUTH");
    fs::write(path, serde_json::to_vec(&config)?)?;
    let provider = ProviderFixture::start(vec![
        Script::Raw(skill_activation::tool_call(
            "call_spawn",
            "spawn_agent",
            serde_json::json!({"task_name":"refused","message":"Go","fork_turns":"none",
                "agent_type":GATEWAY_AUTH}),
        )),
        Script::Success,
    ]);
    let key = [("CORP_LLM_AUTH", GATEWAY_AUTH)];
    let mut service = spawn_with(&root, provider.address, &key);
    let address = await_ready(&root, &mut service);
    let session = create(address);
    prompt(address, &session, "msg_spawn_refused", "Delegate");
    permission_residuals::wait_session_idle(address, &session);
    let told = permission_boundaries::output(&provider, "call_spawn");
    assert!(
        told.contains("[private]") && !told.contains(GATEWAY_AUTH),
        "{told}"
    );
    service.kill()?;
    service.wait()?;
    Ok(())
}

/// A helper's own helper is stopped with it, and for the same reason.
#[test]
fn a_nested_helper_is_stopped_by_the_time_limit_and_not_by_a_user(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let root = root("subagent-nested-limit");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    priced(&root, "gpt-5.6")?;
    let provider = ProviderFixture::start(vec![
        Script::ToolSubagent {
            call: "call_outer",
            task: "outer",
        },
        Script::ToolSubagent {
            call: "call_inner",
            task: "inner",
        },
        Script::TextThenStall,
        Script::Success,
    ]);
    let mut service = spawn_with(
        &root,
        provider.address,
        &[("GRAPT_SUBAGENT_BUDGET_MS", "3000")],
    );
    await_ready(&root, &mut service);
    let service_path = root.to_str().ok_or("fixture service path is not UTF-8")?;
    let run = cli_continuity::cli(&root, &["run", "--service", service_path, "Nest"]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let causes = || -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let store = EventStore::open(&root.join("database.sqlite3"), "nested-time-limit")?;
        let mut rows = store.connection().prepare(
            "SELECT json_extract(data, '$.reason') FROM event
             WHERE type LIKE 'session.execution.interrupted.%'",
        )?;
        let causes = rows.query_map([], |row| row.get(0))?;
        Ok(causes.collect::<Result<_, _>>()?)
    };
    PollDeadline::new().poll(Duration::from_millis(20), || {
        causes().ok().filter(|causes| causes.len() == 2)
    });
    assert_eq!(causes()?, ["time-limit", "time-limit"]);
    let store = EventStore::open(&root.join("database.sqlite3"), "nested-operations")?;
    let operations: Vec<(String, Option<String>)> = store
        .connection()
        .prepare("SELECT status, error FROM subagent_operation")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    assert_eq!(operations.len(), 2, "{operations:?}");
    assert!(
        operations.iter().all(|(status, error)| status == "failed"
            && error
                .as_ref()
                .is_some_and(|error| error.contains("time limit"))),
        "{operations:?}"
    );
    drop(store);
    service.kill()?;
    service.wait()?;
    Ok(())
}

fn assert_child_and_parent_transcripts(address: SocketAddr, session_id: String) {
    // A CHILD SESSION EXISTS, AND IT RECORDS ITS PARENT. The tool did not
    // answer out of its own head: a real Session was minted, ran, and is
    // attributed to the Session that asked for it.
    let sessions = json(address, "GET", "/api/session", "");
    let rows = sessions["data"]
        .as_array()
        .unwrap_or_else(|| panic!("session list was not an array"));
    let children: Vec<_> = rows
        .iter()
        .filter(|row| row["parentID"].as_str() == Some(session_id.as_str()))
        .collect();
    assert_eq!(
        children.len(),
        1,
        "exactly one child was launched and recorded its parent: {sessions}"
    );
    let child_id = children[0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the child carried no id"));
    assert_ne!(child_id, session_id, "the child is its own Session");

    // THE CHILD REALLY RAN. Its transcript carries the provider's answer, which
    // is the text the loopback script served to the child's own turn.
    let child_history = json(
        address,
        "GET",
        &format!("/api/session/{child_id}/message"),
        "",
    )
    .to_string();
    assert!(
        child_history.contains("Hello from the live provider."),
        "the child's own transcript holds what the provider answered: {child_history}"
    );

    // AND THE PARENT RECEIVED IT AS THE TOOL RESULT, rather than the tool
    // returning something the child never said.
    let parent_history = json(
        address,
        "GET",
        &format!("/api/session/{session_id}/message"),
        "",
    )
    .to_string();
    assert!(
        parent_history.contains("call_subagent_once"),
        "the parent's transcript records the subagent call: {parent_history}"
    );
    assert!(
        parent_history.contains("Hello from the live provider."),
        "the child's answer reached the parent as the tool result: {parent_history}"
    );

    // Check every created session for a product-recorded execution failure.
    let sessions = json(address, "GET", "/api/session", "");
    let ids: Vec<String> = sessions["data"]
        .as_array()
        .unwrap_or_else(|| panic!("session list was not an array"))
        .iter()
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect();
    let mut failed = Vec::new();
    for id in &ids {
        let history = json(address, "GET", &format!("/api/session/{id}/message"), "");
        let count = history["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|message| message["metadata"]["executionFailure"] == true)
            .count();
        if count > 0 {
            failed.push(format!("{id}: {count}"));
        }
    }
    assert!(
        failed.is_empty(),
        "sessions ended in a product-recorded execution failure: {failed:?}"
    );
}

/// The counterexample for the durable-terminal gate.
///
/// The child is launched exactly as above, but its own turn is served a
/// malformed provider response, so its Step settles FAILED rather than `Ended`.
///
/// Nothing about the parent changes: it still gets a tool result back, and the
/// child still leaves the active map. That is the whole point — waiting for a
/// child to stop running proves only that it stopped. If the output were read
/// on liveness alone, whatever text was in the child's transcript would be
/// returned to the parent as an answer the child never successfully gave.
///
/// So the tool must FAIL here, and the operation must not be recorded as
/// completed.
///
/// The refusal this asserts is the `Failed` arm. It used to be the UNSETTLED
/// one, and that was a symptom rather than a fact about the domain: the wait
/// read the child's history before its Step terminal was committed, so an
/// unsettled Step was what a too-early read saw. With the wait corrected the
/// child settles first and the durable terminal is `Failed`, carrying the
/// concrete provider failure class.
#[test]
fn a_child_whose_own_turn_fails_does_not_answer_its_parent() {
    let _journey = process_journey_custody();
    let root = root("subagent-child-failed");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 8_000);
    attended(&root);
    let provider = ProviderFixture::start(vec![
        Script::ToolSubagent {
            call: "call_subagent_failed",
            task: "this child will not succeed",
        },
        // The CHILD's turn: real text, then a refusal. Partial history is what
        // separates "the child failed" from "the child said nothing".
        Script::PartialThenMalformed,
        // The parent, continuing with whatever the tool reported.
        Script::Success,
    ]);
    let provider_bodies = Arc::clone(&provider.bodies);
    let (address, scenario) = Scenario::spawn(&root, provider.address);
    let _approver = approval::Attachment::open(address, "*");

    let session = json(address, "POST", "/api/session", "{}");
    let session_id = session["data"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("session response carried no id"))
        .to_owned();
    let prompt_path = format!("/api/session/{session_id}/prompt");
    let prompt_address = address;
    let prompt = thread::spawn(move || {
        request(
            prompt_address,
            "POST",
            &prompt_path,
            r#"{"id":"msg_subagent_failed","text":"delegate this","delivery":"queue","resume":true}"#,
        )
    });

    approve_the_subagent_ask(address, &session_id);

    let _ = prompt
        .join()
        .unwrap_or_else(|_| panic!("the subagent prompt thread panicked"));
    permission_residuals::wait_session_idle(address, &session_id);

    // The child was still LAUNCHED and still recorded its lineage: the failure
    // is the child's turn, not the admission.
    let sessions = json(address, "GET", "/api/session", "");
    let rows = sessions["data"]
        .as_array()
        .unwrap_or_else(|| panic!("session list was not an array"));
    let children: Vec<_> = rows
        .iter()
        .filter(|row| row["parentID"].as_str() == Some(session_id.as_str()))
        .collect();
    assert_eq!(children.len(), 1, "the child was launched: {sessions}");

    // AND THE TOOL FAILED. The assertion is on the tool part itself rather than
    // on the transcript as a whole: the parent's OWN continuation turn is served
    // a success by this fixture, so the provider's text legitimately appears
    // elsewhere in the transcript. What must not happen is the subagent call
    // reporting a result.
    let parent_history = json(
        address,
        "GET",
        &format!("/api/session/{session_id}/message"),
        "",
    );
    let call = parent_history["data"]
        .as_array()
        .unwrap_or_else(|| panic!("parent history was not an array"))
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .find(|part| part["id"].as_str() == Some("call_subagent_failed"))
        .unwrap_or_else(|| panic!("the parent records no subagent call: {parent_history}"));

    assert_eq!(
        call["state"]["status"], "error",
        "a failed child must fail its tool call: {call}"
    );
    assert!(
        !call.to_string().contains("Partial child text."),
        "a failed child must not hand its parent the text it managed to emit: {call}"
    );

    // THE CONCRETE REFUSAL, not a generic tool error. The failed terminal's
    // detail artifact is folded into the continuation the parent sends onward,
    // so the provider body is where the real reason becomes observable — and
    // asserting it is what stops an EARLIER refusal masking the terminal gate.
    let sent = provider_bodies
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .join(
            "
",
        );
    assert!(
        sent.contains("the child did not succeed: ProviderFailure"),
        "the refusal must name the child's FAILED terminal and its concrete          provider failure class: {sent}"
    );
    scenario.finish();
}

/// Direct child prompts steer its current work and remain usable after it ends.
#[test]
fn a_running_subagent_accepts_a_direct_human_prompt() {
    let _journey = process_journey_custody();
    let root = root("subagent-child-human");
    let _cleanup = terminal_coordination::RootCleanup(root.clone());
    prepare(&root, 30_000);
    attended(&root);
    let entered = Arc::new(terminal_coordination::Phase::new());
    let release = Arc::new(terminal_coordination::Phase::new());
    let provider = ProviderFixture::start(vec![
        Script::ToolSubagent {
            call: "call_child_human",
            task: "summarise the repository",
        },
        Script::HeldTerminalOutput {
            bytes: 64,
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
        Script::SuccessText("The child followed the human direction."),
        Script::ForRequest(|body| {
            if body.contains("Answer the busy queued followup.") {
                Script::SuccessText("The busy queued answer belongs only to the child.")
            } else {
                Script::Success
            }
        }),
        Script::ForRequest(|body| {
            if body.contains("Answer the busy queued followup.") {
                Script::SuccessText("The busy queued answer belongs only to the child.")
            } else {
                Script::Success
            }
        }),
        Script::SuccessText("An independent child followup."),
    ]);
    let (address, scenario) = Scenario::spawn(&root, provider.address);
    let _approver = approval::Attachment::open(address, "*");
    let session = json(address, "POST", "/api/session", "{}");
    let parent = session["data"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("session id absent"))
        .to_owned();
    let (status, body) = request(
        address,
        "POST",
        &format!("/api/session/{parent}/prompt"),
        r#"{"text":"delegate this","resume":true}"#,
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    wait_calls(&provider.calls, 1);
    let child = admit_child_during_preparation(root, address, &parent);
    let prompt_path =
        assert_child_prompt_admission_and_refusals(entered, release, &provider, address, &child);
    permission_residuals::wait_session_idle(address, &parent);
    permission_residuals::wait_session_idle(address, &child);
    let parent_path = format!("/api/session/{parent}/message");
    let parent_history = json(address, "GET", &parent_path, "");
    assert!(
        parent_history
            .to_string()
            .contains("The child followed the human direction."),
        "{parent_history}"
    );
    assert!(
        !parent_history
            .to_string()
            .contains("The busy queued answer belongs only to the child."),
        "{parent_history}"
    );
    let child_history = json(address, "GET", &format!("/api/session/{child}/message"), "");
    assert!(
        child_history
            .to_string()
            .contains("The busy queued answer belongs only to the child."),
        "{child_history}"
    );
    assert!(locked(&provider.bodies)
        .iter()
        .any(|body| body.contains("Follow the human direction instead.")));
    let (status, body) = request(
        address,
        "POST",
        &prompt_path,
        r#"{"text":"Now answer an independent followup.","resume":true}"#,
    );
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    permission_residuals::wait_session_idle(address, &child);
    let history = json(address, "GET", &format!("/api/session/{child}/message"), "");
    assert!(
        history
            .to_string()
            .contains("An independent child followup."),
        "{history}"
    );
    assert_eq!(
        json(address, "GET", &parent_path, ""),
        parent_history,
        "a later child execution must not replace the original tool answer"
    );
    scenario.finish();
}

fn admit_child_during_preparation(root: PathBuf, address: SocketAddr, parent: &str) -> String {
    let marker = root.join("child-preparing");
    let path = root.join("grapt.jsonc");
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap_or_else(|error| panic!("{error}")))
            .unwrap_or_else(|error| panic!("{error}"));
    config["mcp"] = serde_json::json!({"preparing": {
        "type":"local", "command":[if cfg!(windows) {"python"} else {"python3"},
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../grapt-extensions/tests/support/mcp-required-startup-peer.py"),
            marker, "all-handshakes"],
        "timeout":{"startup":5_000,"catalog":1_000}
    }});
    fs::write(&path, config.to_string()).unwrap_or_else(|error| panic!("{error}"));
    approve_the_subagent_ask(address, parent);
    let child = PollDeadline::new()
        .poll(Duration::from_millis(10), || {
            let sessions = json(address, "GET", "/api/session", "");
            marker
                .exists()
                .then(|| {
                    sessions["data"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|row| row["parentID"].as_str() == Some(parent))
                        .and_then(|row| row["id"].as_str())
                        .map(str::to_owned)
                })
                .flatten()
        })
        .unwrap_or_else(|| panic!("child never reached MCP preparation"));
    child
}

fn assert_child_prompt_admission_and_refusals(
    entered: Arc<terminal_coordination::Phase>,
    release: Arc<terminal_coordination::Phase>,
    provider: &ProviderFixture,
    address: SocketAddr,
    child: &str,
) -> String {
    let prompt_path = format!("/api/session/{child}/prompt");
    let (early_status, early_body) = request(
        address,
        "POST",
        &prompt_path,
        r#"{"text":"Keep the original task and use the human direction.","delivery":"steer","resume":true}"#,
    );
    entered
        .wait("child provider arrival", &provider.stop)
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        early_status,
        200,
        "{}",
        String::from_utf8_lossy(&early_body)
    );
    let first_child = locked(&provider.bodies).get(1).cloned().unwrap_or_default();
    assert!(
        first_child.contains("summarise the repository")
            && first_child.contains("Keep the original task"),
        "preparation steering must preserve the original task: {first_child}"
    );
    let (status, body) = request(
        address,
        "POST",
        &prompt_path,
        r#"{"id":"msg_child_human_steer","text":"Follow the human direction instead.","delivery":"steer","resume":true}"#,
    );
    let (queued_status, queued_body) = request(
        address,
        "POST",
        &prompt_path,
        r#"{"id":"msg_child_human_queue","text":"Answer the busy queued followup.","delivery":"queue","resume":true}"#,
    );
    // Release the provider before checking refusals.
    release.release();
    assert_eq!(
        status,
        200,
        "direct child prompt refused: {}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(
        queued_status,
        200,
        "{}",
        String::from_utf8_lossy(&queued_body)
    );
    prompt_path
}
