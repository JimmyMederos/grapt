//! An interrupted turn resumes after a restart under the USD limit it has
//! left, never under none: what it billed before the restart counts, and a
//! spend that cannot be read keeps it from resuming at all.
use super::unknown_effect::{answering, start_configured, Journey};
use super::*;

/// The bundled catalog's gpt-5.6 rates, USD per million tokens.
const MODEL: &str = "gpt-5.6";
/// $0.015: one $0.009 call fits, a second one passes it.
const LIMIT: f64 = 0.015;
/// The status a resume refused for an unreadable spend leaves.
const UNVERIFIABLE: &str = "could not be read";

/// One response of `body_events` billing 1000 input and 250 output tokens,
/// $0.009 at gpt-5.6's rates.
fn billed(body_events: Vec<serde_json::Value>) -> Script {
    let usage = serde_json::json!({"type":"response.completed","response":{"usage":{
        "input_tokens":1_000,
        "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},
        "output_tokens":250,
        "output_tokens_details":{"reasoning_tokens":0},
        "total_tokens":1_250}}});
    let body = body_events
        .iter()
        .chain([&usage])
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    Script::Raw(body)
}

fn tool_call(call: &str, tool: &str, arguments: serde_json::Value) -> Script {
    let item = format!("item_{call}");
    billed(vec![
        serde_json::json!({"type":"response.output_item.added","item":{
            "type":"function_call","id":item,"call_id":call,"name":tool}}),
        serde_json::json!({"type":"response.function_call_arguments.delta",
            "item_id":item,"delta":arguments.to_string()}),
        serde_json::json!({"type":"response.function_call_arguments.done","item_id":item}),
    ])
}

/// How the interrupted turn is set up.
#[derive(Clone, Copy)]
struct Turn {
    /// Whether the configured catalog carries the model's cost.
    priced: bool,
    /// The prompt's `maxBudgetUsd`.
    limit: f64,
    /// Whether the turn first delegates to a subagent that bills one call.
    delegates: bool,
    /// Whether an earlier turn without a limit met a server error, and this
    /// turn a rate limit. Each was retried.
    refused: bool,
    /// Whether the rate limit's mark is erased before the restart, leaving
    /// the record a server error leaves.
    unmarked: bool,
}

const TURN: Turn = Turn {
    priced: true,
    limit: LIMIT,
    delegates: false,
    refused: false,
    unmarked: false,
};

/// Route the service to a priced gpt-5.6 over the Responses family; the
/// configured catalog carries its cost only when `priced`.
fn priced_route(turn: Turn) -> impl FnOnce(&Path) {
    move |service: &Path| {
        provider_profile::configure_provider_route(service, "openai-responses")
            .unwrap_or_else(|error| panic!("provider route: {error}"));
        for name in ["grapt.jsonc", "model-catalog.json", "account-models.json"] {
            let path = service.join(name);
            let text =
                fs::read_to_string(&path).unwrap_or_else(|error| panic!("fixture read: {error}"));
            fs::write(&path, text.replace("gpt-live", MODEL))
                .unwrap_or_else(|error| panic!("fixture write: {error}"));
        }
        if turn.priced {
            let path = service.join("model-catalog.json");
            let mut catalog: serde_json::Value = serde_json::from_slice(
                &fs::read(&path).unwrap_or_else(|error| panic!("catalog read: {error}")),
            )
            .unwrap_or_else(|error| panic!("catalog JSON: {error}"));
            catalog["openai"]["models"][MODEL]["cost"] =
                serde_json::json!({"input":4,"output":20,"cache_read":0.4,"cache_write":5});
            fs::write(&path, catalog.to_string())
                .unwrap_or_else(|error| panic!("catalog write: {error}"));
        }
    }
}

/// Prompt under the turn's limit, let a billed call enter the held tool,
/// then lose the server with the turn in flight and restart it.
fn interrupted_under_budget(
    label: &str,
    turn: Turn,
) -> (Journey, process_fixture::ManagedChild, SocketAddr) {
    let mut journey = start_configured(label, false, priced_route(turn), |workspace| {
        fs::write(workspace.join("notes.txt"), "resume fixture\n")
            .unwrap_or_else(|error| panic!("workspace file: {error}"));
        let delegation = [
            tool_call(
                "call_budget_delegate",
                "subagent",
                serde_json::json!({"task":"count the notes"}),
            ),
            billed(vec![
                serde_json::json!({"type":"response.output_text.delta","delta":"one note"}),
                serde_json::json!({"type":"response.output_text.done"}),
            ]),
        ];
        let refused = |status, body| Script::Refused { status, body };
        let refusals = [
            refused(500, r#"{"error":{"type":"server_error"}}"#),
            Script::SuccessText("earlier"),
            refused(429, r#"{"error":{"type":"rate_limit_exceeded"}}"#),
        ];
        (turn.refused.then_some(refusals).into_iter().flatten())
            .chain(turn.delegates.then_some(delegation).into_iter().flatten())
            .chain([
                tool_call("call_budget_hold", "held_hold", serde_json::json!({})),
                tool_call(
                    "call_budget_read",
                    "read",
                    serde_json::json!({"path":"notes.txt"}),
                ),
                Script::SuccessText("must not run past the carried limit"),
            ])
            .collect()
    });
    let (address, session) = (journey.address, journey.session.clone());
    let _approver = approval::Attachment::open(address, "*");
    let path = format!("/api/session/{session}/prompt");
    if turn.refused {
        let earlier = r#"{"id":"msg_earlier","text":"earlier","delivery":"queue","resume":true}"#;
        json(address, "POST", &path, earlier);
        permission_residuals::wait_session_idle(address, &session);
    }
    let prompt = serde_json::json!({"id":"msg_budget_turn","text":"continue the work",
        "delivery":"queue","resume":true,"maxBudgetUsd":turn.limit});
    json(address, "POST", &path, &prompt.to_string());
    let entered = journey.workspace.join(".held-entered1");
    answering(address, &session, "the held call", || entered.exists());
    journey.child.stop_after_witness(&journey.service);
    if turn.unmarked {
        erase_mark(&journey.service).unwrap_or_else(|error| panic!("erase the mark: {error}"));
    }
    // The resume starts before any approver attaches.
    let config = journey.service.join("global-config");
    fs::create_dir_all(&config).unwrap_or_else(|error| panic!("global-config: {error}"));
    fs::write(
        config.join("grapt.json"),
        r#"{"permission":{"held_hold":"allow","read":"allow"}}"#,
    )
    .unwrap_or_else(|error| panic!("global-config write: {error}"));
    let mut restarted = spawn(&journey.service, journey.provider.address);
    let address = await_ready(&journey.service, &mut restarted);
    (journey, restarted, address)
}

fn erase_mark(service: &Path) -> rusqlite::Result<()> {
    let db = rusqlite::Connection::open(service.join("database.sqlite3"))?;
    let erase = "UPDATE provider_attempt_accounting SET unbilled = 0 WHERE unbilled = 1";
    assert_eq!(db.execute(erase, [])?, 1, "the rate limit was not marked");
    Ok(())
}

fn status_message(address: SocketAddr, session: &str) -> String {
    let info = json(address, "GET", &format!("/api/session/{session}"), "");
    info["data"]["state"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[cfg(target_os = "linux")]
#[test]
fn a_resumed_turn_spends_only_what_its_limit_has_left() {
    let _custody = process_journey_custody();
    let (journey, mut restarted, address) = interrupted_under_budget("resume-budget-left", TURN);
    let session = journey.session.clone();
    // $0.009 billed before the restart leaves $0.006: the resumed call is
    // admitted alone, bills $0.009, and no third call follows it.
    answering(address, &session, "the resumed call", || {
        journey.provider.calls.load(Ordering::SeqCst) >= 2
    });
    permission_residuals::wait_session_idle(address, &session);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        journey.provider.calls.load(Ordering::SeqCst),
        2,
        "the resumed turn ran past the limit its prompt set"
    );
    let resumed = locked(&journey.provider.bodies)[1].clone();
    assert!(resumed.contains("The server restarted"), "{resumed}");
    finish(&journey, &mut restarted);
}

#[cfg(target_os = "linux")]
#[test]
fn an_unreadable_spend_keeps_a_budgeted_turn_from_resuming() {
    let _custody = process_journey_custody();
    let unpriced = Turn {
        priced: false,
        ..TURN
    };
    let unmarked = Turn {
        refused: true,
        unmarked: true,
        ..TURN
    };
    for (label, turn, sent) in [("unpriced", unpriced, 1), ("unmarked", unmarked, 4)] {
        let label = format!("resume-budget-{label}");
        let (journey, mut restarted, address) = interrupted_under_budget(&label, turn);
        let message = refused(address, &journey.session, UNVERIFIABLE);
        assert!(
            message.contains(UNVERIFIABLE) && message.contains("follow-up"),
            "no refusal names the unreadable spend: {message:?}"
        );
        let calls = journey.provider.calls.load(Ordering::SeqCst);
        assert_eq!(calls, sent, "a turn resumed without its USD limit");
        finish(&journey, &mut restarted);
    }
}

/// A refusal before the model ran billed nothing, and what its retry billed is
/// known; an earlier turn's unknown spend is not this turn's.
#[cfg(target_os = "linux")]
#[test]
fn a_turn_retried_after_a_rate_limit_still_resumes() {
    let _custody = process_journey_custody();
    let turn = Turn {
        refused: true,
        ..TURN
    };
    let (journey, mut restarted, address) = interrupted_under_budget("resume-budget-retry", turn);
    answering(address, &journey.session, "the resumed call", || {
        journey.provider.calls.load(Ordering::SeqCst) >= 5
    });
    finish(&journey, &mut restarted);
}

fn finish(journey: &Journey, restarted: &mut process_fixture::ManagedChild) {
    restarted.stop_after_witness(&journey.service);
    process_fixture::cleanup(&journey.workspace);
    process_fixture::cleanup(&journey.service);
}

/// Waits for the restarted server to name why it did not resume `session`.
fn refused(address: SocketAddr, session: &str, cause: &str) -> String {
    let wait = PollDeadline::new();
    while wait.pending() && !status_message(address, session).contains(cause) {
        thread::sleep(Duration::from_millis(20));
    }
    status_message(address, session)
}

/// What a subagent billed under the turn counts against its limit: the
/// parent's own $0.018 leaves $0.007 of $0.025, the child's $0.009 none.
#[cfg(target_os = "linux")]
#[test]
fn a_subagents_spend_counts_against_the_resumed_limit() {
    let _custody = process_journey_custody();
    let turn = Turn {
        limit: 0.025,
        delegates: true,
        ..TURN
    };
    let (journey, mut restarted, address) = interrupted_under_budget("resume-budget-child", turn);
    let session = journey.session.clone();
    let message = refused(address, &session, "already spent");
    assert!(
        message.contains("$0.0270") && message.contains("follow-up"),
        "the resume left out what the subagent billed: {message:?}"
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        journey.provider.calls.load(Ordering::SeqCst),
        3,
        "a turn resumed past the limit its subagent spent"
    );
    finish(&journey, &mut restarted);
}

/// Holds the helper's answer until its parent is idle.
static HELPER_GATE: std::sync::LazyLock<[Arc<Barrier>; 2]> =
    std::sync::LazyLock::new(|| [Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2))]);

fn parent_or_held_helper(body: &str) -> Script {
    let answer = billed(vec![
        serde_json::json!({"type":"response.output_text.delta","delta":"noted"}),
        serde_json::json!({"type":"response.output_text.done"}),
    ]);
    match answer {
        Script::Raw(body_text) if !body.contains("function_call_output") => Script::HeldRaw {
            body: body_text,
            entered: Arc::clone(&HELPER_GATE[0]),
            release: Arc::clone(&HELPER_GATE[1]),
        },
        answer => answer,
    }
}

fn spawning(call: &str, name: &str) -> Script {
    let task = serde_json::json!({"task_name":name,"message":name,"fork_turns":"none"});
    tool_call(call, "spawn_agent", task)
}

/// Prompt a journey's parent with `prompt` once `scripts` are ready.
fn delegating(
    label: &str,
    prompt: &serde_json::Value,
    scripts: Vec<Script>,
) -> (Journey, approval::Attachment) {
    let journey = start_configured(label, false, priced_route(TURN), |_| scripts);
    let approver = approval::Attachment::open(journey.address, "*");
    let path = format!("/api/session/{}/prompt", journey.session);
    json(journey.address, "POST", &path, &prompt.to_string());
    (journey, approver)
}

/// One value `sql` reads for the journey's parent.
fn recorded<T: rusqlite::types::FromSql>(journey: &Journey, sql: &str) -> T {
    rusqlite::Connection::open(journey.service.join("database.sqlite3"))
        .and_then(|db| db.query_row(sql, [&journey.session], |row| row.get(0)))
        .unwrap_or_else(|error| panic!("journey evidence: {error}"))
}

fn calls(journey: &Journey) -> usize {
    journey.provider.calls.load(Ordering::SeqCst)
}

const ENDED_HELPERS: &str = "SELECT COUNT(*) FROM subagent_operation
    WHERE parent_session_id = ?1 AND status IN ('completed', 'failed')";
const WAKE_LIMITS: &str = "SELECT json_group_array(json_array(
        json_extract(data, '$.input.data.metadata.maxSteps'),
        round(json_extract(data, '$.input.data.metadata.maxBudgetUsd'), 6)))
    FROM event WHERE aggregate_id = ?1 AND id LIKE 'evt_agent_result_wake_%'";

/// The turn a helper's result starts runs under what its parent's turn left:
/// three $0.009 calls leave $0.003 of $0.03, and two Steps one of three. A
/// turn that used its Steps up, or failed on them, is followed by none.
#[cfg(target_os = "linux")]
#[test]
fn a_woken_parent_spends_only_what_its_turn_has_left() {
    let _custody = process_journey_custody();
    for (cap, wakes) in [(3, "[[1,0.003]]"), (2, "[]"), (1, "[]")] {
        let mut scripts = vec![spawning("call_budget_spawn", "counter")];
        scripts.extend([(); 2].map(|()| Script::ForRequest(parent_or_held_helper)));
        scripts.push(Script::Success);
        let prompt = serde_json::json!({"text":"delegate the count","maxBudgetUsd":0.03,
            "metadata":{"maxSteps":cap}});
        let (mut journey, _approver) = delegating("wake-budget", &prompt, scripts);
        let (address, session) = (journey.address, journey.session.clone());
        let turn = usize::min(cap, 2) + 1;
        answering(address, &session, "the helper's call", || {
            calls(&journey) >= turn
        });
        let _ = HELPER_GATE[0].wait();
        permission_residuals::wait_session_idle(address, &session);
        let _ = HELPER_GATE[1].wait();
        answering(address, &session, "the helper's end", || {
            recorded::<i64>(&journey, ENDED_HELPERS) == 1
        });
        thread::sleep(Duration::from_millis(600));
        permission_residuals::wait_session_idle(address, &session);
        assert_eq!(recorded::<String>(&journey, WAKE_LIMITS), wakes, "{cap}");
        assert_eq!(calls(&journey), turn + usize::from(cap == 3));
        journey.child.stop_after_witness(&journey.service);
        process_fixture::cleanup(&journey.workspace);
        process_fixture::cleanup(&journey.service);
    }
}

/// The parent starts two helpers that each stop at an ask of their own. After
/// it `tally_notes` answers, and `hold_notes` would make two calls more.
fn siblings(body: &str) -> Script {
    let hold = |call| tool_call(call, "held_hold", serde_json::json!({}));
    match (body.contains("call_tally"), body.contains("call_holder")) {
        (true, false) => spawning("call_holder", "hold_notes"),
        (true, true) => parent_or_held_helper("function_call_output"),
        _ if body.contains("function_call_output") && body.contains("tally_notes") => {
            parent_or_held_helper(body)
        }
        _ if body.contains("function_call_output") => hold("call_again"),
        _ => hold("call_ask"),
    }
}

/// A woken parent and a helper still at work spend from one allowance. Seven
/// $0.009 calls leave $0.007 of $0.07, so the helper's next call is its last.
/// Apart, the parent's turn would leave the helper room for another.
#[cfg(target_os = "linux")]
#[test]
fn a_woken_parent_shares_its_allowance_with_a_running_helper() {
    let _custody = process_journey_custody();
    let mut scripts = vec![spawning("call_tally", "tally_notes")];
    scripts.extend([(); 8].map(|()| Script::ForRequest(siblings)));
    let prompt = serde_json::json!({"text":"delegate twice","maxBudgetUsd":0.07});
    let (mut journey, _approver) = delegating("wake-shared", &prompt, scripts);
    for call in 1..=3 {
        let release = journey.workspace.join(format!(".held-release{call}"));
        fs::write(release, "").unwrap_or_else(|error| panic!("release: {error}"));
    }
    let (address, session) = (journey.address, journey.session.clone());
    answering(address, &session, "both helpers' calls", || {
        calls(&journey) >= 5
    });
    permission_residuals::wait_session_idle(address, &session);
    let [tally, holder] = ["ASC", "DESC"].map(|order| {
        let first = format!(
            "SELECT child_session_id FROM subagent_operation
             WHERE parent_session_id = ?1 ORDER BY rowid {order} LIMIT 1"
        );
        let child: String = recorded(&journey, &first);
        let ask = permission_boundaries::pending(address, &child, "call_ask");
        (child, ask)
    });
    permission_boundaries::reply(address, &tally.0, &tally.1, "once");
    answering(address, &session, "the woken call", || calls(&journey) >= 7);
    permission_residuals::wait_session_idle(address, &session);
    assert_eq!(recorded::<String>(&journey, WAKE_LIMITS), "[[null,0.07]]");
    permission_boundaries::reply(address, &holder.0, &holder.1, "once");
    answering(address, &holder.0, "the helper's end", || {
        recorded::<i64>(&journey, ENDED_HELPERS) == 2
    });
    thread::sleep(Duration::from_millis(600));
    assert_eq!(calls(&journey), 8, "the turn spent past its limit");
    journey.child.stop_after_witness(&journey.service);
    process_fixture::cleanup(&journey.workspace);
    process_fixture::cleanup(&journey.service);
}

/// A priced service that runs commands and helpers unasked and unconfined, so their
/// process ids are the host's.
fn commanding() -> impl FnOnce(&Path) {
    let route = priced_route(TURN);
    move |service| {
        route(service);
        let config = service.join("global-config");
        let written = fs::create_dir_all(&config).and_then(|()| {
            let unconfined = serde_json::json!({"sandbox":{"enabled":false},
                "permission":{"shell":"allow","spawn_agent":"allow"}});
            fs::write(config.join("grapt.json"), unconfined.to_string())
        });
        written.unwrap_or_else(|error| panic!("global-config: {error}"));
    }
}

/// The parent starts a helper that stops at an ask, and leaves a command
/// running. The helper would make two calls more.
fn helper_and_command(body: &str) -> Script {
    let hold = |call| tool_call(call, "held_hold", serde_json::json!({}));
    match (body.contains("call_holder"), body.contains("call_command")) {
        (true, false) => {
            let command =
                "i=0; until [ -e go ] || [ $i -ge 1500 ]; do sleep 0.02; i=$((i+1)); done";
            let command = serde_json::json!({"command":command,"run_in_background":true});
            tool_call("call_command", "shell", command)
        }
        (true, true) => parent_or_held_helper("function_call_output"),
        _ if body.contains("function_call_output") => hold("call_again"),
        _ => hold("call_ask"),
    }
}

/// [`a_woken_parent_shares_its_allowance_with_a_running_helper`], woken by the
/// end of a command, whose record is delivered with the wake. Five $0.009
/// calls leave $0.005 of $0.05, so the helper's next call is its last.
#[cfg(target_os = "linux")]
#[test]
fn a_parent_its_command_wakes_shares_its_allowance_with_a_running_helper() {
    let _custody = process_journey_custody();
    let mut journey = start_configured("wake-shared-shell", false, commanding(), |_| {
        let mut scripts = vec![spawning("call_holder", "hold_notes")];
        scripts.extend([(); 7].map(|()| Script::ForRequest(helper_and_command)));
        scripts
    });
    let (address, session) = (journey.address, journey.session.clone());
    let _approver = approval::Attachment::open(address, "*");
    for call in 1..=2 {
        let release = journey.workspace.join(format!(".held-release{call}"));
        fs::write(release, "").unwrap_or_else(|error| panic!("release: {error}"));
    }
    let prompt = serde_json::json!({"text":"delegate and build","maxBudgetUsd":0.05});
    let path = format!("/api/session/{session}/prompt");
    json(address, "POST", &path, &prompt.to_string());
    polling::wait_calls(&journey.provider.calls, 4);
    let parked = PollDeadline::new().poll(Duration::from_millis(10), || {
        let active = json(address, "GET", "/api/session/active", "");
        let row = &active["data"][&session];
        (row["commandRunning"] == true && row["executionID"].is_null()).then_some(())
    });
    assert!(parked.is_some(), "the parent never parked on its command");
    let child = "SELECT child_session_id FROM subagent_operation WHERE parent_session_id = ?1";
    let child: String = recorded(&journey, child);
    let ask = permission_boundaries::pending(address, &child, "call_ask");
    fs::write(journey.workspace.join("go"), "").unwrap_or_else(|error| panic!("go: {error}"));
    polling::wait_calls(&journey.provider.calls, 5);
    permission_residuals::wait_session_idle(address, &session);
    let limit = "SELECT round(json_extract(data, '$.input.data.metadata.maxBudgetUsd'), 6)
        FROM event WHERE aggregate_id = ?1 AND type LIKE 'session.input.admitted.%'
        AND json_extract(data, '$.inputID') LIKE 'msg_shell_wake_%'";
    assert_eq!(recorded::<f64>(&journey, limit), 0.05);
    permission_boundaries::reply(address, &child, &ask, "once");
    answering(address, &child, "the helper's end", || {
        recorded::<i64>(&journey, ENDED_HELPERS) == 1
    });
    thread::sleep(Duration::from_millis(600));
    assert_eq!(calls(&journey), 6, "the turn spent past its limit");
    journey.child.stop_after_witness(&journey.service);
    process_fixture::cleanup(&journey.workspace);
    process_fixture::cleanup(&journey.service);
}

/// Two $0.009 calls pass a turn's $0.015, so no turn may follow for the
/// command it left running: the command is stopped, with its children.
#[cfg(target_os = "linux")]
#[test]
fn a_spent_budget_stops_the_command_its_turn_left_running() -> session_stop::TestResult {
    let _custody = process_journey_custody();
    let command = serde_json::json!({"command":"sh stop-tree.sh tree","run_in_background":true});
    let answer = serde_json::json!({"type":"response.output_text.delta","delta":"running"});
    let ended = serde_json::json!({"type":"response.output_text.done"});
    let mut journey = start_configured("background-budget", false, commanding(), |_| {
        vec![
            tool_call("call_budget_tree", "shell", command),
            billed(vec![answer, ended]),
        ]
    });
    let mut processes = session_stop::Processes::new(&journey.workspace)?;
    let path = format!("/api/session/{}/prompt", journey.session);
    let prompt = serde_json::json!({"text":"build","maxBudgetUsd":LIMIT});
    json(journey.address, "POST", &path, &prompt.to_string());
    let tree = processes.observe_started("tree")?;
    polling::wait_calls(&journey.provider.calls, 2);
    permission_residuals::wait_session_idle(journey.address, &journey.session);
    let gone = PollDeadline::within(Duration::from_secs(10));
    while !session_stop::tree_ended(&tree)? {
        assert!(gone.pending(), "the command outlived its budget");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(400));
    assert_eq!(calls(&journey), 2);
    drop(processes);
    journey.child.stop_after_witness(&journey.service);
    process_fixture::cleanup(&journey.workspace);
    process_fixture::cleanup(&journey.service);
    Ok(())
}
