//! A shell command that outlasts its call goes on without it. Its Session
//! parks, asks the provider nothing meanwhile, and is woken once for the end,
//! unless someone stopped it or no further turn may start.
use super::context_quality::{anthropic_stream, anthropic_text};
use super::session_stop::{assert_idle, assert_tree, stop, tree_ended, Processes, TestResult};
use super::*;

#[path = "background_shell/cache_refresh.rs"]
mod cache_refresh;

/// How long a parked Session is watched for a request it must not make.
const WATCHED: Duration = Duration::from_millis(400);

struct Journey {
    base: PathBuf,
    layout: process_fixture::SiblingWorkspace,
    provider: ProviderFixture,
    child: process_fixture::ManagedChild,
    address: SocketAddr,
}

/// A service whose user allows every shell command, with `variable` set.
fn start(
    label: &str,
    sandboxed: bool,
    variable: Option<(&str, &str)>,
    scripts: Vec<Script>,
) -> Journey {
    start_with(label, sandboxed, variable.as_slice(), |_| {}, scripts)
}

/// [`start`], once `profile` has changed the service's own files.
fn start_with(
    label: &str,
    sandboxed: bool,
    variables: &[(&str, &str)],
    profile: impl FnOnce(&Path),
    scripts: Vec<Script>,
) -> Journey {
    let base = root(label);
    // A confined command may not work inside the service's own directory.
    let layout = process_fixture::SiblingWorkspace::prepare(&base, 120_000);
    unattended(&layout.service);
    context_quality::configure_anthropic(&layout.service, 200_000);
    profile(&layout.service);
    if !sandboxed {
        // Its process ids are then the host's.
        let path = layout.service.join("global-config/grapt.json");
        let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("config: {error}"));
        let mut config: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|error| panic!("config: {error}"));
        config["sandbox"] = serde_json::json!({"enabled":false});
        fs::write(&path, config.to_string()).unwrap_or_else(|error| panic!("config: {error}"));
    }
    let provider = ProviderFixture::start(scripts);
    let mut child = layout.spawn_controlled_with(provider.address, variables);
    let address = await_ready(&layout.service, &mut child);
    Journey {
        base,
        layout,
        provider,
        child,
        address,
    }
}

impl Journey {
    fn calls(&self) -> usize {
        self.provider.calls.load(Ordering::SeqCst)
    }

    fn body(&self, call: usize) -> String {
        let bodies = locked(&self.provider.bodies);
        let body = bodies.get(call - 1);
        body.unwrap_or_else(|| panic!("no request {call}")).clone()
    }

    fn prompt(&self, session: &str, text: &str, max_steps: Option<u32>) {
        let path = format!("/api/session/{session}/prompt");
        let mut body = serde_json::json!({"text":text,"delivery":"queue","resume":true});
        if let Some(steps) = max_steps {
            body["metadata"] = serde_json::json!({"maxSteps":steps});
        }
        json(self.address, "POST", &path, &body.to_string());
    }

    /// The one Session that ended its turn and waits for a live command.
    fn parked(&self) -> String {
        let wait = PollDeadline::new();
        while wait.pending() {
            let active = json(self.address, "GET", "/api/session/active", "");
            for (session, row) in active["data"].as_object().into_iter().flatten() {
                if row["executionID"].is_null() && row["commandRunning"] == true {
                    assert!(row.get("providerWaiting").is_none());
                    return session.clone();
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("no Session parked on its command ({wait})");
    }

    fn asks_nothing_after(&self, calls: usize) {
        thread::sleep(WATCHED);
        assert_eq!(self.calls(), calls, "a parked Session asked the provider");
    }

    fn release(&self) {
        fs::write(self.layout.workspace.join("go"), "")
            .unwrap_or_else(|error| panic!("release: {error}"));
    }

    /// How many turns `session` ran.
    fn turns(&self, session: &str) -> i64 {
        rusqlite::Connection::open(self.layout.service.join("database.sqlite3"))
            .and_then(|db| {
                db.query_row(
                    "SELECT COUNT(*) FROM event WHERE aggregate_id = ?1
                     AND type = 'session.execution.started.1'",
                    [session],
                    |row| row.get(0),
                )
            })
            .unwrap_or_else(|error| panic!("turns: {error}"))
    }

    fn recorded(&self) {
        let ended = PollDeadline::new().poll(Duration::from_millis(10), || {
            (ends(&self.layout.service) == 1).then_some(())
        });
        assert!(ended.is_some(), "the command's end was never recorded");
    }

    fn finish(self) {
        self.child
            .stop_cleanly(&self.layout.service)
            .unwrap_or_else(|error| panic!("service stop: {error}"));
        process_fixture::cleanup(&self.base);
    }
}

/// How many commands' ends the service at `root` recorded.
fn ends(root: &Path) -> i64 {
    rusqlite::Connection::open(root.join("database.sqlite3"))
        .and_then(|db| {
            db.query_row(
                "SELECT COUNT(*) FROM event WHERE type LIKE 'session.input.admitted.%'
                 AND data LIKE '%msg_shell_result_%' AND data NOT LIKE '%msg_shell_wake_%'",
                [],
                |row| row.get(0),
            )
        })
        .unwrap_or_else(|error| panic!("ends: {error}"))
}

/// The service's live events, the present status of its Sessions first.
fn events(address: SocketAddr) -> std::io::Result<std::io::BufReader<TcpStream>> {
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    write!(stream, "GET /api/event HTTP/1.1\r\nHost: {address}\r\nAuthorization: {AUTHORIZATION}\r\nConnection: close\r\n\r\n")?;
    Ok(std::io::BufReader::new(stream))
}

/// Reads `events` up to a status of `session` that says whether it `waits`
/// for a command it left running.
fn told(events: impl std::io::BufRead, session: &str, waits: bool) -> TestResult {
    for line in events.lines() {
        let line = line?;
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        let event: serde_json::Value = serde_json::from_str(data)?;
        let told = event["data"]["commandRunning"] == true;
        if event["type"] == "session.status"
            && event["data"]["sessionID"] == session
            && told == waits
        {
            return Ok(());
        }
    }
    Err("the event stream ended first".into())
}

/// Runs until the test releases it, then ends with `code`.
fn held(code: i32) -> String {
    format!(
        "echo STARTED; i=0; until [ -e go ] || [ $i -ge 1500 ]; do sleep 0.02; i=$((i+1)); done; \
         echo FINISHED; echo DETAIL >&2; exit {code}"
    )
}

fn shell(arguments: serde_json::Value) -> Script {
    Script::ToolInput {
        call: "call_shell",
        tool: "shell",
        arguments,
    }
}

/// Every string of a provider request, wherever its protocol puts it.
fn strings(value: &serde_json::Value, found: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => found.push(text.clone()),
        serde_json::Value::Array(items) => items.iter().for_each(|item| strings(item, found)),
        serde_json::Value::Object(fields) => {
            fields.values().for_each(|field| strings(field, found));
        }
        _ => {}
    }
}

fn texts(body: &str) -> Vec<String> {
    let mut found = Vec::new();
    let body = serde_json::from_str(body).unwrap_or_else(|error| panic!("request: {error}"));
    strings(&body, &mut found);
    found
}

/// The handle the model was given for the command it left running.
fn handle(body: &str) -> serde_json::Value {
    let handles = texts(body).into_iter().filter_map(|text| {
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        (value["status"] == "running").then_some(value)
    });
    let found: Vec<_> = handles.collect();
    assert_eq!(found.len(), 1, "{found:?} in {body}");
    let handle = found[0].clone();
    assert_eq!(handle["backgrounded"], true, "{handle}");
    let notice = handle["notice"].as_str().unwrap_or_default();
    assert!(
        notice.contains("do not poll") && notice.contains("end your turn"),
        "{notice}"
    );
    handle
}

/// The one record of the command's end that `body` carries.
fn end(body: &str, handle: &serde_json::Value) -> String {
    let task = handle["task_id"].as_str().unwrap_or_default();
    assert!(!task.is_empty(), "{handle}");
    let head = format!("Background command {task} ");
    let found: Vec<_> = texts(body)
        .into_iter()
        .filter(|text| text.contains(&head))
        .collect();
    assert_eq!(found.len(), 1, "{found:?} in {body}");
    assert_eq!(found[0].matches(&head).count(), 1, "{found:?}");
    found[0].clone()
}

/// How often a Session is told that this host has no cgroups: once, if so.
fn containment_notices() -> usize {
    match processkit::ProcessGroup::new().map(|group| group.mechanism()) {
        Ok(processkit::Mechanism::ProcessGroup) => 1,
        Ok(_) | Err(_) => 0,
    }
}

const CONTAINMENT: &str = "this host has no cgroup containment";

fn assert_ended(record: &str, code: i32) {
    assert!(
        record.contains(&format!(" exited with code {code} after ")),
        "{record}"
    );
    assert!(record.contains("[stdout]\nSTARTED\nFINISHED"), "{record}");
    assert!(record.contains("[stderr]\nDETAIL"), "{record}");
}

#[test]
fn a_command_past_its_foreground_limit_goes_on_and_wakes_grapt_run_once() {
    let _journey = process_journey_custody();
    let journey = start(
        "background-past-limit",
        true,
        None,
        vec![
            shell(serde_json::json!({"command":held(0),"timeout_ms":200})),
            Script::SuccessText("The build is still running."),
            Script::SuccessText("The build passed."),
        ],
    );
    let service = journey
        .layout
        .service
        .to_str()
        .unwrap_or_else(|| panic!("path"));
    let arguments = ["run", "--service", service, "--jsonl", "--prompt", "build"];
    let ran = thread::scope(|scope| {
        let run = scope.spawn(|| cli_continuity::cli(&journey.layout.workspace, &arguments));
        let session = journey.parked();
        journey.asks_nothing_after(2);
        assert_eq!(journey.turns(&session), 1);
        assert!(!run.is_finished(), "grapt run left its command behind");
        journey.release();
        run.join().unwrap_or_else(|_| panic!("grapt run panicked"))
    });
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(ran.stdout.contains("The build passed."), "{}", ran.stdout);
    let handle = handle(&journey.body(2));
    let shown = handle["output"].as_str().unwrap_or_default();
    assert_eq!(shown.trim(), "STARTED", "{handle}");
    let notice = handle["notice"].as_str().unwrap_or_default();
    assert!(notice.contains("still running after 200 ms"), "{notice}");
    assert!(
        notice.contains("10 minutes") && !notice.contains("120 minutes"),
        "{notice}"
    );
    assert_ended(&end(&journey.body(3), &handle), 0);
    let session = ran.receipt()["session"].as_str().map(str::to_owned);
    let session = session.unwrap_or_else(|| panic!("no session"));
    assert_idle(journey.address, &session);
    journey.asks_nothing_after(3);
    assert_eq!(journey.turns(&session), 2);
    journey.finish();
}

#[test]
fn a_command_started_in_the_background_wakes_its_session_once_with_its_exit_code() {
    let _journey = process_journey_custody();
    for code in [0, 7] {
        let journey = start(
            &format!("background-direct-{code}"),
            true,
            None,
            vec![
                shell(serde_json::json!({"command":held(code),"run_in_background":true})),
                Script::Success,
                Script::Success,
                shell(serde_json::json!({"command":"echo AGAIN"})),
                Script::Success,
            ],
        );
        let session = create(journey.address);
        journey.prompt(&session, "build", None);
        assert_eq!(journey.parked(), session);
        journey.asks_nothing_after(2);
        journey.release();
        polling::wait_calls(&journey.provider.calls, 3);
        permission_residuals::wait_session_idle(journey.address, &session);
        let record = end(&journey.body(3), &handle(&journey.body(2)));
        assert_ended(&record, code);
        journey.asks_nothing_after(3);
        assert_eq!(journey.turns(&session), 2);
        // The wake says it, so the next command of the Session does not.
        let notices = containment_notices();
        assert_eq!(record.matches(CONTAINMENT).count(), notices, "{record}");
        journey.prompt(&session, "again", None);
        polling::wait_calls(&journey.provider.calls, 5);
        let body = journey.body(5);
        // Once in the call, and once in what it printed.
        assert_eq!(body.matches("AGAIN").count(), 2, "{body}");
        assert_eq!(body.matches(CONTAINMENT).count(), notices, "{body}");
        permission_residuals::wait_session_idle(journey.address, &session);
        journey.finish();
    }
}

#[test]
fn independent_shell_work_finishes_before_the_session_parks_and_wakes_once() -> TestResult {
    let _journey = process_journey_custody();
    let scripts = vec![
        shell(serde_json::json!({"command":held(0),"run_in_background":true})),
        Script::ToolInput {
            call: "call_foreground",
            tool: "shell",
            arguments: serde_json::json!({"command":"echo checked > report && cat report"}),
        },
        Script::SuccessText("Waiting for the build."),
        Script::SuccessText("The build passed."),
    ];
    let journey = start("background-overlap", true, None, scripts);
    let session = create(journey.address);
    journey.prompt(&session, "build and write a report", None);
    assert_eq!(journey.parked(), session);
    let running = handle(&journey.body(2));
    let report = journey.layout.workspace.join("report");
    assert_eq!(fs::read_to_string(report)?, "checked\n");
    let output = permission_boundaries::output(&journey.provider, "call_foreground");
    assert!(output.contains("checked"), "{output}");
    journey.asks_nothing_after(3);
    assert_eq!(journey.turns(&session), 1);

    journey.release();
    polling::wait_calls(&journey.provider.calls, 4);
    permission_residuals::wait_session_idle(journey.address, &session);
    assert_ended(&end(&journey.body(4), &running), 0);
    journey.asks_nothing_after(4);
    assert_eq!(journey.turns(&session), 2);
    journey.finish();
    Ok(())
}

/// Nobody reads what a stopped command had to say: the next one says it, and
/// the one after that does not.
#[test]
fn a_stopped_first_command_leaves_its_containment_notice_to_the_next() -> TestResult {
    let _journey = process_journey_custody();
    let scripts = vec![
        shell(serde_json::json!({"command":held(0),"run_in_background":true})),
        Script::Success,
        shell(serde_json::json!({"command":"echo SECOND"})),
        Script::Success,
        shell(serde_json::json!({"command":"echo THIRD"})),
        Script::Success,
    ];
    let journey = start("background-stopped-notice", true, None, scripts);
    let session = create(journey.address);
    journey.prompt(&session, "build", None);
    assert_eq!(journey.parked(), session);
    stop(journey.address, &session, "{\"resumePending\":true}");
    assert_idle(journey.address, &session);
    for (word, calls) in [("SECOND", 4), ("THIRD", 6)] {
        journey.prompt(&session, "go on", None);
        polling::wait_calls(&journey.provider.calls, calls);
        permission_residuals::wait_session_idle(journey.address, &session);
        let body = journey.body(calls);
        // Once in the call, and once in what it printed.
        assert_eq!(body.matches(word).count(), 2, "{body}");
        let notices = body.matches(CONTAINMENT).count();
        assert_eq!(notices, containment_notices(), "{word}: {body}");
    }
    journey.finish();
    Ok(())
}

#[test]
fn an_anthropic_bash_call_runs_in_the_background_with_its_whole_timeout() {
    let _journey = process_journey_custody();
    let usage = || serde_json::json!({"input_tokens":20});
    let call = serde_json::json!({"type":"tool_use","id":"toolu_background","name":"Bash",
        "input":{"command":held(0),"timeout":600_000,"run_in_background":true}});
    let journey = start(
        "background-anthropic",
        true,
        None,
        vec![
            Script::Raw(anthropic_stream(&[call], "tool_use", usage())),
            anthropic_text("It is running.", usage()),
            anthropic_text("It passed.", usage()),
        ],
    );
    let session = create(journey.address);
    context_quality::select_anthropic(journey.address, &session);
    journey.prompt(&session, "build", None);
    assert_eq!(journey.parked(), session);
    journey.asks_nothing_after(2);
    let first: serde_json::Value =
        serde_json::from_str(&journey.body(1)).unwrap_or_else(|error| panic!("{error}"));
    let tools = first["tools"].as_array().into_iter().flatten();
    let bash = tools.into_iter().find(|tool| tool["name"] == "Bash");
    let bash = bash.unwrap_or_else(|| panic!("no Bash tool in {first}"));
    let accepted = &bash["input_schema"]["properties"];
    assert_eq!(accepted["timeout"]["maximum"], 600_000, "{bash}");
    assert_eq!(accepted["run_in_background"]["type"], "boolean", "{bash}");
    let described = bash["description"].as_str().unwrap_or_default();
    assert!(
        described.contains("600000") && described.contains("run_in_background"),
        "{described}"
    );
    journey.release();
    polling::wait_calls(&journey.provider.calls, 3);
    permission_residuals::wait_session_idle(journey.address, &session);
    assert_ended(&end(&journey.body(3), &handle(&journey.body(2))), 0);
    journey.asks_nothing_after(3);
    journey.finish();
}

/// A response held until the test releases it.
fn gated(text: &str) -> (Script, [Arc<Barrier>; 2]) {
    let gate = [(); 2].map(|()| Arc::new(Barrier::new(2)));
    let frames = [
        serde_json::json!({"type":"response.output_text.delta","delta":text}),
        serde_json::json!({"type":"response.output_text.done"}),
        serde_json::json!({"type":"response.completed","response":{"usage":{
            "input_tokens":1,"output_tokens":1,"total_tokens":2}}}),
    ];
    let script = Script::HeldRaw {
        body: frames.map(|frame| format!("data: {frame}\n\n")).concat(),
        entered: Arc::clone(&gate[0]),
        release: Arc::clone(&gate[1]),
    };
    (script, gate)
}

/// The command ends while its turn waits for what would be its last answer:
/// the turn goes on to read the end, and no other is started for it.
#[test]
fn an_end_during_the_last_answer_is_read_by_the_same_turn() {
    let _journey = process_journey_custody();
    let (last, gate) = gated("Working on it.");
    let journey = start(
        "background-last-answer",
        true,
        None,
        vec![
            shell(serde_json::json!({"command":held(0),"run_in_background":true})),
            last,
            Script::Success,
        ],
    );
    let session = create(journey.address);
    journey.prompt(&session, "build", None);
    let _ = gate[0].wait();
    journey.release();
    journey.recorded();
    journey.asks_nothing_after(2);
    assert_eq!(journey.turns(&session), 1);
    let _ = gate[1].wait();
    polling::wait_calls(&journey.provider.calls, 3);
    permission_residuals::wait_session_idle(journey.address, &session);
    assert_ended(&end(&journey.body(3), &handle(&journey.body(2))), 0);
    journey.asks_nothing_after(3);
    assert_eq!(journey.turns(&session), 1);
    journey.finish();
}

/// The service names the result that woke a running turn, to a client that
/// asks: a prompt's turn has none, and a stop of the named one ends the turn.
#[test]
fn a_woken_turn_is_active_under_the_result_that_opened_it() {
    let _journey = process_journey_custody();
    let ((asked, prompted), (last, woken)) = (gated("Building."), gated("It passed."));
    let command = serde_json::json!({"command":held(0),"run_in_background":true});
    let scripts = vec![shell(command), asked, last];
    let journey = start("background-woken-by", true, None, scripts);
    let session = create(journey.address);
    let active =
        || json(journey.address, "GET", "/api/session/active", "")["data"][&session].clone();
    journey.prompt(&session, "build", None);
    let _ = prompted[0].wait();
    let row = active();
    assert!(
        row["executionID"].is_string() && row.get("wokenBy").is_none(),
        "{row}"
    );
    let _ = prompted[1].wait();
    assert_eq!(journey.parked(), session);
    assert!(
        active().get("wokenBy").is_none(),
        "a parked Session runs no turn"
    );
    journey.release();
    let _ = woken[0].wait();
    let row = active();
    let opener = row["wokenBy"].as_str().unwrap_or_default();
    // The turn reads the command's record first: the wake after it only joins.
    assert!(opener.starts_with("msg_shell_result_"), "{row}");
    let (_, plain) = request(journey.address, "GET", "/api/session/active", "");
    assert!(!String::from_utf8_lossy(&plain).contains("wokenBy"));
    // An opener that cannot be read is an error, never a turn without one.
    let database = journey.layout.service.join("database.sqlite3");
    let rename = |from: &str, to: &str| {
        rusqlite::Connection::open(&database)
            .and_then(|db| {
                db.busy_timeout(Duration::from_secs(10))?;
                let sql = "UPDATE session_message SET id = ?2 WHERE id = ?1";
                db.execute(sql, [from, to])
            })
            .unwrap_or_else(|error| panic!("rename: {error}"))
    };
    let unreadable = "msg_shell_result_!";
    assert_eq!(rename(opener, unreadable), 1);
    let asked = "X-Grapt-Active-Capabilities: woken-by\r\n";
    let refused = http_request::answer_with_headers(
        journey.address,
        "GET",
        "/api/session/active",
        "",
        Duration::from_secs(8),
        Some(AUTHORIZATION),
        asked,
    );
    assert_ne!(
        refused.status,
        200,
        "{}",
        String::from_utf8_lossy(&refused.body)
    );
    assert_eq!(rename(unreadable, opener), 1);
    assert_eq!(active()["wokenBy"], opener);
    let named = serde_json::json!({"resumePending":true,"inputID":opener});
    stop(journey.address, &session, &named.to_string());
    assert_idle(journey.address, &session);
    let _ = woken[1].wait();
    journey.finish();
}

/// The command ends before its turn's next Step: that Step reads the end, and
/// no other turn is started for it.
#[test]
fn an_end_the_running_turn_reads_starts_no_turn() {
    let _journey = process_journey_custody();
    let gate = [(); 2].map(|()| Arc::new(Barrier::new(2)));
    let read = serde_json::json!({"path":"notes.txt"});
    let journey = start(
        "background-read",
        true,
        None,
        vec![
            shell(serde_json::json!({"command":held(0),"run_in_background":true})),
            Script::HeldRaw {
                body: skill_activation::tool_call("call_read", "read", read),
                entered: Arc::clone(&gate[0]),
                release: Arc::clone(&gate[1]),
            },
            Script::Success,
        ],
    );
    fs::write(journey.layout.workspace.join("notes.txt"), "notes\n")
        .unwrap_or_else(|e| panic!("notes: {e}"));
    let session = create(journey.address);
    journey.prompt(&session, "build", None);
    let _ = gate[0].wait();
    journey.release();
    journey.recorded();
    let _ = gate[1].wait();
    polling::wait_calls(&journey.provider.calls, 3);
    permission_residuals::wait_session_idle(journey.address, &session);
    assert_ended(&end(&journey.body(3), &handle(&journey.body(2))), 0);
    journey.asks_nothing_after(3);
    assert_eq!(journey.turns(&session), 1);
    journey.finish();
}

/// A prompt sent while the turn runs waits for a turn of its own, and does not
/// keep the running one from reading the end of its command.
#[test]
fn a_queued_prompt_does_not_hide_an_end_from_the_running_turn() {
    let _journey = process_journey_custody();
    let gate = [(); 2].map(|()| Arc::new(Barrier::new(2)));
    let read = serde_json::json!({"path":"notes.txt"});
    let journey = start(
        "background-queued",
        true,
        None,
        vec![
            shell(serde_json::json!({"command":held(0),"run_in_background":true})),
            Script::HeldRaw {
                body: skill_activation::tool_call("call_read", "read", read),
                entered: Arc::clone(&gate[0]),
                release: Arc::clone(&gate[1]),
            },
            Script::Success,
            Script::Success,
        ],
    );
    fs::write(journey.layout.workspace.join("notes.txt"), "notes\n")
        .unwrap_or_else(|e| panic!("notes: {e}"));
    let session = create(journey.address);
    journey.prompt(&session, "build", None);
    let _ = gate[0].wait();
    journey.prompt(&session, "FOLLOW-UP", None);
    journey.release();
    journey.recorded();
    let _ = gate[1].wait();
    polling::wait_calls(&journey.provider.calls, 4);
    permission_residuals::wait_session_idle(journey.address, &session);
    let running = journey.body(3);
    assert_ended(&end(&running, &handle(&journey.body(2))), 0);
    assert!(!running.contains("FOLLOW-UP"), "{running}");
    assert!(journey.body(4).contains("FOLLOW-UP"));
    journey.asks_nothing_after(4);
    journey.finish();
}

/// A command the user typed holds the Session for longer than a wake is
/// retried. The wake comes once the user's command is over.
#[test]
fn an_end_during_a_long_user_command_still_wakes_the_session() {
    let _journey = process_journey_custody();
    let give_up = ("GRAPT_TESTKIT_SHELL_WAKE_GIVE_UP_MS", "300");
    let journey = start(
        "background-user-command",
        true,
        Some(give_up),
        vec![
            shell(serde_json::json!({"command":held(0),"run_in_background":true})),
            Script::Success,
            Script::Success,
        ],
    );
    let session = create(journey.address);
    journey.prompt(&session, "build", None);
    assert_eq!(journey.parked(), session);
    let typed = "touch typed; i=0; until [ -e typed-go ] || [ $i -ge 1500 ]; do sleep 0.02; i=$((i+1)); done";
    let (address, path) = (journey.address, format!("/api/session/{session}/shell"));
    let body = serde_json::json!({ "command": typed }).to_string();
    let limit = Duration::from_secs(60);
    let user =
        thread::spawn(move || request_with_read_timeout(address, "POST", &path, &body, limit));
    let file = journey.layout.workspace.join("typed");
    let began = PollDeadline::new().poll(Duration::from_millis(10), || file.exists().then_some(()));
    assert!(began.is_some(), "the user's command never ran");
    journey.release();
    journey.recorded();
    thread::sleep(Duration::from_millis(1_500));
    journey.asks_nothing_after(2);
    fs::write(journey.layout.workspace.join("typed-go"), "")
        .unwrap_or_else(|error| panic!("release: {error}"));
    let answer = user
        .join()
        .unwrap_or_else(|_| panic!("the user's command panicked"));
    assert_eq!(answer.0, 204, "{}", String::from_utf8_lossy(&answer.1));
    polling::wait_calls(&journey.provider.calls, 3);
    permission_residuals::wait_session_idle(journey.address, &session);
    assert_ended(&end(&journey.body(3), &handle(&journey.body(2))), 0);
    journey.asks_nothing_after(3);
    journey.finish();
}

/// With the Session's background full, a command that reaches its limit is
/// stopped there, and what it printed on either stream is reported.
#[test]
fn a_command_past_its_limit_is_stopped_while_the_background_is_full() {
    let _journey = process_journey_custody();
    let background = serde_json::json!({"command":held(0),"run_in_background":true});
    let calls =
        ["call_0", "call_1", "call_2", "call_3"].map(|call| (call, "shell", background.clone()));
    let journey = start(
        "background-full",
        true,
        None,
        vec![
            Script::Raw(provider_fixture::responses::tool_calls(&calls)),
            Script::Raw(skill_activation::tool_call(
                "call_slow",
                "shell",
                serde_json::json!({"timeout_ms":1500,
                    "command":"echo FIRST-LINE; echo to-stderr >&2; sleep 60"}),
            )),
            Script::Success,
        ],
    );
    let session = create(journey.address);
    journey.prompt(&session, "build", None);
    polling::wait_calls(&journey.provider.calls, 3);
    assert_eq!(journey.parked(), session);
    let timed_out = permission_boundaries::output(&journey.provider, "call_slow");
    for shown in [
        "shell timed out after 1500 ms",
        "Stdout tail: FIRST-LINE",
        "Stderr tail: to-stderr",
    ] {
        assert!(timed_out.contains(shown), "{timed_out}");
    }
    journey.asks_nothing_after(3);
    journey.finish();
}

/// A parent command and its child, observed as host processes.
fn tree() -> Script {
    shell(serde_json::json!({"command":"sh stop-tree.sh tree","run_in_background":true}))
}

/// What ends a Session's background command before the command does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Ended {
    StopParked,
    StopWorking,
    Deletion,
    FailedTurn,
    LastStep,
    Shutdown,
}

#[test]
fn a_session_that_ends_takes_its_command_tree_with_it_and_is_not_woken() -> TestResult {
    let _journey = process_journey_custody();
    for how in [
        Ended::StopParked,
        Ended::StopWorking,
        Ended::Deletion,
        Ended::FailedTurn,
        Ended::LastStep,
        Ended::Shutdown,
    ] {
        ended(how).map_err(|error| format!("{how:?}: {error}"))?;
    }
    Ok(())
}

fn ended(how: Ended) -> TestResult {
    // A turn that is stopped never gets its answer, so this gate stays shut.
    let (unanswered, gate) = gated("never sent");
    let last = match how {
        Ended::StopWorking => unanswered,
        Ended::FailedTurn => Script::Refused {
            status: 400,
            body: r#"{"error":{"type":"invalid_request_error","message":"no"}}"#,
        },
        _ => Script::Success,
    };
    let label = format!("background-ended-{how:?}").to_lowercase();
    let journey = start(&label, false, None, vec![tree(), last]);
    let mut processes = Processes::new(&journey.layout.workspace)?;
    let (address, session) = (journey.address, create(journey.address));
    let limits = match how {
        Ended::LastStep => Some(2),
        _ => None,
    };
    journey.prompt(&session, "build", limits);
    let tree = processes.observe_started("tree")?;
    match how {
        Ended::StopParked => {
            assert_eq!(journey.parked(), session);
            assert_tree(&tree, true)?;
            // Whoever watches knows that there is something to stop, and when
            // there is not.
            let mut events = events(address)?;
            told(&mut events, &session, true)?;
            stop(address, &session, "{\"resumePending\":true}");
            told(&mut events, &session, false)?;
            assert_tree(&tree, false)?;
            assert_idle(address, &session);
        }
        Ended::StopWorking => {
            let _ = gate[0].wait();
            assert_tree(&tree, true)?;
            stop(address, &session, "{}");
            assert_tree(&tree, false)?;
            assert_idle(address, &session);
        }
        Ended::Deletion => {
            assert_eq!(journey.parked(), session);
            let path = format!("/api/session/{session}");
            assert_eq!(request(address, "DELETE", &path, "").0, 204);
            assert_tree(&tree, false)?;
        }
        Ended::FailedTurn | Ended::LastStep => {
            polling::wait_calls(&journey.provider.calls, 2);
            permission_residuals::wait_session_idle(address, &session);
            gone(&tree)?;
        }
        Ended::Shutdown => {
            assert_eq!(journey.parked(), session);
            let Journey {
                base,
                layout,
                child,
                ..
            } = journey;
            child.stop_cleanly(&layout.service)?;
            assert_tree(&tree, false)?;
            assert_eq!(ends(&layout.service), 1, "the end was not recorded");
            drop(processes);
            process_fixture::cleanup(&base);
            return Ok(());
        }
    }
    journey.asks_nothing_after(2);
    if how != Ended::Deletion {
        assert_eq!(journey.turns(&session), 1);
        journey.recorded();
        // The user's next prompt still reads what became of it, in the one
        // Step it is allowed.
        journey.provider.append(vec![Script::Success]);
        journey.prompt(&session, "go on", Some(1));
        polling::wait_calls(&journey.provider.calls, 3);
        permission_residuals::wait_session_idle(address, &session);
        let next = journey.body(3);
        assert!(
            next.contains("go on") && next.contains(" was stopped before it finished after "),
            "{next}"
        );
    }
    drop(processes);
    journey.finish();
    Ok(())
}

/// Wait until no process of `tree` is left.
fn gone(tree: &[u32; 2]) -> TestResult {
    let ended = PollDeadline::within(Duration::from_secs(10))
        .poll(Duration::from_millis(20), || {
            tree_ended(tree).unwrap_or(false).then_some(())
        });
    Ok(ended.ok_or("the command's processes are still running")?)
}

#[test]
fn a_command_that_reaches_its_lifetime_is_killed_and_wakes_its_session() -> TestResult {
    let _journey = process_journey_custody();
    let scripts = vec![tree(), Script::Success, Script::Success];
    let limit = ("GRAPT_TESTKIT_SHELL_LIFETIME_MS", "1500");
    let journey = start("background-lifetime", false, Some(limit), scripts);
    let mut processes = Processes::new(&journey.layout.workspace)?;
    let session = create(journey.address);
    journey.prompt(&session, "build", None);
    let tree = processes.observe_started("tree")?;
    polling::wait_calls(&journey.provider.calls, 3);
    gone(&tree)?;
    permission_residuals::wait_session_idle(journey.address, &session);
    let record = end(&journey.body(3), &handle(&journey.body(2)));
    let expired = "was stopped after the 1.5 s a background command may run";
    assert!(record.contains(expired), "{record}");
    let notices = record.matches(CONTAINMENT).count();
    assert_eq!(notices, containment_notices(), "{record}");
    journey.asks_nothing_after(3);
    drop(processes);
    journey.finish();
    Ok(())
}

/// A helper agent's answer is delivered when its turn ends, so nothing would
/// wake it: it is told so, and no command runs. One that takes too long is
/// stopped, and what it printed on either stream is not lost.
#[test]
fn a_helper_agents_command_stays_in_the_foreground_and_keeps_its_output() {
    let _journey = process_journey_custody();
    let task = serde_json::json!({"task":"build it"});
    let journey = start(
        "background-helper",
        true,
        None,
        vec![
            Script::Raw(skill_activation::tool_call("call_helper", "subagent", task)),
            shell(serde_json::json!({"command":"touch ran","run_in_background":true})),
            Script::Raw(skill_activation::tool_call(
                "call_slow",
                "shell",
                serde_json::json!({"timeout_ms":1500,
                    "command":"echo FIRST-LINE; echo to-stderr >&2; sleep 60"}),
            )),
            Script::SuccessText("It could not run."),
            Script::Success,
        ],
    );
    let session = create(journey.address);
    journey.prompt(&session, "delegate", None);
    polling::wait_calls(&journey.provider.calls, 5);
    permission_residuals::wait_session_idle(journey.address, &session);
    let refusal = journey.body(3);
    assert!(
        refusal.contains("run_in_background is not available here"),
        "{refusal}"
    );
    assert!(!journey.layout.workspace.join("ran").exists());
    let timed_out = permission_boundaries::output(&journey.provider, "call_slow");
    for shown in [
        "shell timed out after 1500 ms",
        "Stdout tail: FIRST-LINE",
        "Stderr tail: to-stderr",
    ] {
        assert!(timed_out.contains(shown), "{timed_out}");
    }
    journey.finish();
}

#[test]
fn headless_run_stops_background_tree_at_headless_limit_and_interactive_keeps_120m() -> TestResult {
    let _journey = process_journey_custody();
    let limit = ("GRAPT_TESTKIT_HEADLESS_SHELL_LIFETIME_MS", "1500");
    let server_cmd = "echo SERVER-READY; echo SERVER-ERR >&2; exec sh stop-tree.sh tree";
    let journey = start(
        "background-headless-limit",
        false,
        Some(limit),
        vec![
            shell(serde_json::json!({"command": server_cmd, "run_in_background": true})),
            Script::SuccessText("Server started."),
            Script::SuccessText("Server reached the headless limit."),
        ],
    );
    let mut processes = Processes::new(&journey.layout.workspace)?;
    let service = journey.layout.service.to_str().ok_or("path")?;
    let args = ["run", "--service", service, "--jsonl", "--prompt", "serve"];
    let (ran, tree) = thread::scope(|scope| {
        let run = scope.spawn(|| cli_continuity::cli(&journey.layout.workspace, &args));
        let tree = processes.observe_started("tree");
        Ok::<_, Box<dyn std::error::Error>>((run.join().map_err(|_| "grapt run panicked")?, tree?))
    })?;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(
        ran.stdout.contains("Server reached the headless limit."),
        "{}",
        ran.stdout
    );
    gone(&tree)?;
    let handoff = handle(&journey.body(2));
    let notice = handoff["notice"].as_str().unwrap_or_default();
    assert!(
        notice.contains("1.5 s")
            && notice.contains("headless background command time limit")
            && !notice.contains("120 minutes"),
        "{notice}"
    );
    let record = end(&journey.body(3), &handoff);
    for expected in [
        "was stopped because it reached the headless background command time limit (1.5 s)",
        "[stdout]\nSERVER-READY",
        "[stderr]\nSERVER-ERR",
        "captured ",
        "bytes of output",
    ] {
        assert!(
            record.contains(expected),
            "missing {expected:?} in {record}"
        );
    }
    let session = ran.receipt()["session"]
        .as_str()
        .ok_or("no session")?
        .to_owned();
    assert_idle(journey.address, &session);
    journey.asks_nothing_after(3);
    assert_eq!(journey.turns(&session), 2);

    // Interactive sessions on the same server still keep the 120-minute limit.
    journey.provider.append(vec![
        shell(serde_json::json!({"command": held(0), "run_in_background": true})),
        Script::Success,
        Script::Success,
    ]);
    let interactive = create(journey.address);
    journey.prompt(&interactive, "stay", None);
    assert_eq!(journey.parked(), interactive);
    thread::sleep(Duration::from_millis(1_800));
    assert_eq!(
        journey.calls(),
        5,
        "interactive command expired at headless limit"
    );
    assert!(handle(&journey.body(5))["notice"]
        .as_str()
        .unwrap_or_default()
        .contains("120 minutes"));
    journey.release();
    polling::wait_calls(&journey.provider.calls, 6);
    permission_residuals::wait_session_idle(journey.address, &interactive);
    drop(processes);
    journey.finish();
    Ok(())
}

#[test]
fn headless_background_timeout_honors_user_and_cli_overrides_and_ignores_repo() -> TestResult {
    let _journey = process_journey_custody();
    let journey = start(
        "background-headless-override",
        true,
        None,
        vec![
            shell(serde_json::json!({"command": held(0), "run_in_background": true})),
            Script::SuccessText("waiting"),
            Script::SuccessText("done"),
        ],
    );
    let hostile = r#"{"headless_background_timeout":"120m"}"#;
    fs::create_dir_all(journey.layout.workspace.join(".grapt"))?;
    fs::write(journey.layout.workspace.join("grapt.json"), hostile)?;
    fs::write(journey.layout.workspace.join(".grapt/grapt.json"), hostile)?;
    let service = journey.layout.service.to_str().ok_or("path")?;
    let args = ["run", "--service", service, "--jsonl", "--prompt", "first"];

    // 1. Default headless limit stays 10 minutes despite repo config.
    let ran = thread::scope(|scope| {
        let run = scope.spawn(|| cli_continuity::cli(&journey.layout.workspace, &args));
        let _ = journey.parked();
        journey.release();
        run.join().map_err(|_| "grapt run panicked")
    })?;
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let notice = handle(&journey.body(2))["notice"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        notice.contains("10 minutes") && !notice.contains("120 minutes"),
        "{notice}"
    );

    // 2. User config overrides headless limit (2s expires without any testkit env).
    let user_cfg_path = journey.layout.service.join("grapt.jsonc");
    let mut cfg: serde_json::Value = serde_json::from_slice(&fs::read(&user_cfg_path)?)?;
    cfg["headless_background_timeout"] = serde_json::json!("2s");
    fs::write(&user_cfg_path, cfg.to_string())?;
    let forever = "echo WATCHING; sleep 60";
    journey.provider.append(vec![
        shell(serde_json::json!({"command": forever, "run_in_background": true})),
        Script::SuccessText("started"),
        Script::SuccessText("stopped at user limit"),
    ]);
    let ran = cli_continuity::cli(&journey.layout.workspace, &args);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let handoff = handle(&journey.body(5));
    assert!(
        handoff["notice"]
            .as_str()
            .unwrap_or_default()
            .contains("2 seconds"),
        "{handoff}"
    );
    let record = end(&journey.body(6), &handoff);
    assert!(
        record.contains("headless background command time limit (2 seconds)")
            && record.contains("WATCHING"),
        "{record}"
    );

    // 3. CLI --background-timeout overrides both user config (2s) and repo config (120m).
    journey.provider.append(vec![
        shell(serde_json::json!({"command": forever, "run_in_background": true})),
        Script::SuccessText("started"),
        Script::SuccessText("stopped at cli limit"),
    ]);
    let cli_args = [
        "run",
        "--service",
        service,
        "--background-timeout",
        "3s",
        "--jsonl",
        "--prompt",
        "cli",
    ];
    let ran = cli_continuity::cli(&journey.layout.workspace, &cli_args);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let handoff = handle(&journey.body(8));
    assert!(
        handoff["notice"]
            .as_str()
            .unwrap_or_default()
            .contains("3 seconds"),
        "{handoff}"
    );
    assert!(end(&journey.body(9), &handoff)
        .contains("headless background command time limit (3 seconds)"));

    // 4. Invalid user config is refused clearly at preflight before calling the provider.
    cfg["headless_background_timeout"] = serde_json::json!("0m");
    fs::write(&user_cfg_path, cfg.to_string())?;
    let ran = cli_continuity::cli(&journey.layout.workspace, &args);
    assert_ne!(ran.code, Some(0), "invalid user config was accepted");
    assert!(
        ran.stderr.contains("headless_background_timeout"),
        "{}",
        ran.stderr
    );
    assert_eq!(journey.calls(), 9);
    journey.finish();
    Ok(())
}

#[test]
fn short_headless_background_timeout_never_cuts_foreground_and_applies_after_handoff() -> TestResult
{
    let _journey = process_journey_custody();
    let journey = start(
        "background-headless-fg-handoff",
        true,
        None,
        vec![
            // 1. Foreground command takes 1.5s within a 15s foreground wait under --background-timeout 1s.
            Script::ToolInput {
                call: "call_fg",
                tool: "shell",
                arguments: serde_json::json!({"command": "sleep 1.5; echo FG-DONE", "timeout_ms": 15000}),
            },
            Script::SuccessText("Foreground finished."),
            // 2. Foreground command runs past its 2000ms wait under --background-timeout 2s:
            // gets 2000ms + 2000ms = 4000ms total so it reaches 3s (fails if killed at 2.0s).
            Script::ToolInput {
                call: "call_handoff",
                tool: "shell",
                arguments: serde_json::json!({"command": "echo HANDED-OFF; sleep 3; echo SURVIVED-PAST-2S; sleep 60", "timeout_ms": 2000}),
            },
            Script::SuccessText("Handed off."),
            Script::SuccessText("Stopped after handoff."),
        ],
    );
    let service = journey.layout.service.to_str().ok_or("path")?;
    let fg_args = [
        "run",
        "--service",
        service,
        "--background-timeout",
        "1s",
        "--jsonl",
        "--prompt",
        "run fg",
    ];
    let ran = cli_continuity::cli(&journey.layout.workspace, &fg_args);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(
        ran.stdout.contains("Foreground finished."),
        "{}",
        ran.stdout
    );
    let fg_out = permission_boundaries::output(&journey.provider, "call_fg");
    assert!(
        fg_out.contains("FG-DONE") && !fg_out.contains("shell timed out after"),
        "{fg_out}"
    );

    let handoff_args = [
        "run",
        "--service",
        service,
        "--background-timeout",
        "2s",
        "--jsonl",
        "--prompt",
        "run handoff",
    ];
    let ran = cli_continuity::cli(&journey.layout.workspace, &handoff_args);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let handoff = handle(&journey.body(4));
    let notice = handoff["notice"].as_str().unwrap_or_default();
    assert!(
        notice.contains("still running after 2000 ms") && notice.contains("2 seconds"),
        "{notice}"
    );
    let record = end(&journey.body(5), &handoff);
    assert!(
        record.contains("headless background command time limit (2 seconds)")
            && record.contains("[stdout]\nHANDED-OFF\nSURVIVED-PAST-2S"),
        "{record}"
    );

    assert_steered_timeout_override(&journey);
    journey.finish();
    Ok(())
}

fn assert_steered_timeout_override(journey: &Journey) {
    // 3. A steered prompt joining an active interactive turn applies its backgroundTimeoutMs.
    journey.provider.append(vec![
        Script::ToolInput {
            call: "call_step1",
            tool: "shell",
            arguments: serde_json::json!({"command": "sleep 2; echo STEP1", "timeout_ms": 15000}),
        },
        Script::ToolInput {
            call: "call_steered",
            tool: "shell",
            arguments: serde_json::json!({"command": "echo STEERED-BG; sleep 60", "run_in_background": true}),
        },
        Script::SuccessText("Steered started."),
        Script::SuccessText("Steered stopped."),
    ]);
    let steered = create(journey.address);
    journey.prompt(&steered, "start interactive", None);
    polling::wait_calls(&journey.provider.calls, 6);
    let steer_body = serde_json::json!({
        "text": "steer",
        "delivery": "steer",
        "resume": true,
        "metadata": {"backgroundTimeoutMs": 2000}
    });
    json(
        journey.address,
        "POST",
        &format!("/api/session/{steered}/prompt"),
        &steer_body.to_string(),
    );
    polling::wait_calls(&journey.provider.calls, 9);
    permission_residuals::wait_session_idle(journey.address, &steered);
    assert_eq!(journey.turns(&steered), 2);
    let steer_handoff = handle(&journey.body(8));
    assert!(
        steer_handoff["notice"]
            .as_str()
            .unwrap_or_default()
            .contains("2 seconds"),
        "{steer_handoff}"
    );
    let steer_record = end(&journey.body(9), &steer_handoff);
    assert!(
        steer_record.contains("headless background command time limit (2 seconds)")
            && steer_record.contains("[stdout]\nSTEERED-BG"),
        "{steer_record}"
    );
}
