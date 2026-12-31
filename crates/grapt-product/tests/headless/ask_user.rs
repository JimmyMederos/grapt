//! A question outlives the call, the turn and the service that asked it, and
//! what its user says reaches the model once: at the next step of a turn at
//! work, or by one wake of an idle Session.
use super::*;

#[path = "ask_user/bounds.rs"]
mod bounds;
#[path = "ask_user/recovery.rs"]
mod recovery;

const ANSWER: &str = r#"{"answer":{"color":"Violet","features":["Fast","Small"]}}"#;

struct Journey {
    root: PathBuf,
    provider: ProviderFixture,
    child: process_fixture::ManagedChild,
    address: SocketAddr,
    session: String,
}

impl Journey {
    /// A service whose Session is about to ask, `attended` by an approver.
    fn start(label: &str, scripts: Vec<Script>) -> Self {
        let root = root(&format!("ask-user-{label}"));
        prepare(&root, 200_000);
        Self::start_in(root, scripts)
    }

    fn start_in(root: PathBuf, scripts: Vec<Script>) -> Self {
        let provider = ProviderFixture::start(scripts);
        let mut child = spawn(&root, provider.address);
        let address = await_ready(&root, &mut child);
        let session = create(address);
        Self {
            root,
            provider,
            child,
            address,
            session,
        }
    }

    fn attend(&self) -> approval::Attachment {
        approval::Attachment::open(self.address, &self.session)
    }

    fn prompt(&self) {
        self.send(&serde_json::json!({"text":"ask my preferences"}));
    }

    fn send(&self, prompt: &serde_json::Value) {
        let path = format!("/api/session/{}/prompt", self.session);
        json(self.address, "POST", &path, &prompt.to_string());
    }

    fn forms(&self) -> Vec<serde_json::Value> {
        let path = format!("/api/session/{}/form", self.session);
        let rows = json(self.address, "GET", &path, "");
        rows["data"].as_array().cloned().unwrap_or_default()
    }

    /// The one question the Session has open.
    fn question(&self) -> serde_json::Value {
        let asked = PollDeadline::new().poll(Duration::from_millis(5), || self.forms().pop());
        asked.unwrap_or_else(|| panic!("no question appeared"))
    }

    fn settle(&self, form: &serde_json::Value, how: &str, body: &str) -> u16 {
        let id = form["id"].as_str().unwrap_or_default();
        let path = format!("/api/session/{}/form/{id}/{how}", self.session);
        request(self.address, "POST", &path, body).0
    }

    fn status(&self, form: &serde_json::Value) -> String {
        let id = form["id"].as_str().unwrap_or_default();
        let path = format!("/api/session/{}/form/{id}/state", self.session);
        let state = json(self.address, "GET", &path, "");
        state["data"]["status"].as_str().unwrap_or_default().into()
    }

    fn calls(&self) -> usize {
        self.provider.calls.load(Ordering::SeqCst)
    }

    /// The Session went idle after exactly `calls` requests, and stays so.
    fn rests_at(&self, calls: usize) {
        let reached = PollDeadline::new().poll(Duration::from_millis(5), || {
            (self.calls() >= calls).then_some(())
        });
        assert!(
            reached.is_some(),
            "only {} of {calls} requests",
            self.calls()
        );
        permission_residuals::wait_session_idle(self.address, &self.session);
        thread::sleep(Duration::from_millis(400));
        assert_eq!(self.calls(), calls, "the Session asked the provider again");
    }

    /// The conversation request `call` carried.
    fn input(&self, call: usize) -> Vec<serde_json::Value> {
        let bodies = locked(&self.provider.bodies);
        let body = bodies.get(call - 1).map(String::as_str).unwrap_or("null");
        let body: serde_json::Value =
            serde_json::from_str(body).unwrap_or_else(|error| panic!("request: {error}"));
        body["input"].as_array().cloned().unwrap_or_default()
    }

    /// Request `later` only appended to what `earlier` sent, so the provider's
    /// cached prefix still holds; what it appended.
    fn appended(&self, earlier: usize, later: usize) -> String {
        let (before, after) = (self.input(earlier), self.input(later));
        assert!(!before.is_empty() && after.len() > before.len());
        assert_eq!(after[..before.len()], before[..], "earlier history changed");
        serde_json::json!(after[before.len()..]).to_string()
    }

    fn restart(&mut self) {
        self.child.stop_after_witness(&self.root);
        self.child = spawn(&self.root, self.provider.address);
        self.address = await_ready(&self.root, &mut self.child);
    }

    fn finish(mut self) {
        self.child.stop_after_witness(&self.root);
        drop(self.child);
        process_fixture::cleanup(&self.root);
    }
}

fn ask() -> Script {
    ask_as("call_question")
}

fn ask_as(call: &'static str) -> Script {
    Script::ToolInput {
        call,
        tool: "request_user_input",
        arguments: serde_json::json!({"questions":[
            {"id":"color","header":"Color","question":"Which color?","options":[{"label":"Blue","description":"Cool"},{"label":"Red","description":"Warm"}]},
            {"id":"features","header":"Features","question":"Which features?","multi_select":true,"options":[{"label":"Fast","description":"Speed"},{"label":"Small","description":"Size"}]}
        ]}),
    }
}

/// What the model was told its call returned, in the conversation of `call`.
fn output(journey: &Journey, call: usize, id: &str) -> String {
    let input = journey.input(call);
    let output = input
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == id)
        .and_then(|item| item["output"].as_str());
    output
        .unwrap_or_else(|| panic!("no result of {id}"))
        .to_owned()
}

fn returned(journey: &Journey, call: usize, id: &str) -> serde_json::Value {
    let output = output(journey, call, id);
    serde_json::from_str(&output).unwrap_or_else(|error| panic!("{output}: {error}"))
}

#[test]
fn a_question_stays_open_past_its_turn_and_one_answer_wakes_the_session_once(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    for mode in ["headless", "answer", "cancel"] {
        let root = root(&format!("ask-user-{mode}"));
        prepare(&root, 200_000);
        let log = question_hooks(&root, mode)?;
        let scripts = vec![ask(), Script::Success, Script::Success];
        let journey = Journey::start_in(root, scripts);
        let attachment = (mode != "headless").then(|| journey.attend());
        journey.prompt();
        // The turn goes on past the call and ends with the question open.
        journey.rests_at(2);
        let told = returned(&journey, 2, "call_question");
        if mode == "headless" {
            assert_eq!(told["status"], "no_user_available", "{told}");
            assert!(journey.forms().is_empty());
        } else {
            let form = journey.question();
            assert_eq!(told["status"], "pending", "{told}");
            assert_eq!(told["question_id"], form["id"]);
            await_question_notification(&log)?;
            // Two windows settle it at once: one wins, and is told once.
            let how = if mode == "answer" { "reply" } else { "cancel" };
            let body = if mode == "answer" { ANSWER } else { "{}" };
            let mut settled = thread::scope(|scope| {
                [(); 2]
                    .map(|()| scope.spawn(|| journey.settle(&form, how, body)))
                    .map(|client| client.join().unwrap_or_default())
            });
            settled.sort_unstable();
            assert_eq!(settled, [204, 409], "{mode}");
            journey.rests_at(3);
            let added = journey.appended(2, 3);
            let (status, words) = match mode {
                "answer" => ("answered", "Violet"),
                _ => ("declined", "Which color?"),
            };
            assert_eq!(
                added
                    .matches(&format!(
                        "your question {}",
                        told["question_id"].as_str().unwrap_or_default()
                    ))
                    .count(),
                1,
                "{added}"
            );
            assert!(added.contains(status) && added.contains(words), "{added}");
            assert!(journey.forms().is_empty());
        }
        assert_hook_events(&log, mode, journey.address, &journey.session)?;
        drop(attachment);
        journey.finish();
    }
    Ok(())
}

/// A turn held at its second request, which `body` then answers.
fn held(body: String) -> (Script, [Arc<Barrier>; 2]) {
    let gate = [(); 2].map(|()| Arc::new(Barrier::new(2)));
    let script = Script::HeldRaw {
        body,
        entered: Arc::clone(&gate[0]),
        release: Arc::clone(&gate[1]),
    };
    (script, gate)
}

fn reading() -> String {
    skill_activation::tool_call(
        "call_read",
        "read",
        serde_json::json!({"path":"absent.txt"}),
    )
}

#[test]
fn an_answer_given_while_the_turn_works_joins_its_next_step_and_wakes_nobody() {
    let _journey = process_journey_custody();
    let (script, [entered, release]) = held(reading());
    let journey = Journey::start("mid-turn", vec![ask(), script, Script::Success]);
    let _attachment = journey.attend();
    journey.prompt();
    entered.wait();
    assert_eq!(journey.settle(&journey.question(), "reply", ANSWER), 204);
    release.wait();
    journey.rests_at(3);
    let added = journey.appended(2, 3);
    assert_eq!(added.matches("The user answered your question").count(), 1);
    assert!(added.contains("Violet") && added.contains("call_read"));
    journey.finish();
}

/// Withdraws the question the request says is pending.
fn withdraw(body: &str) -> Script {
    let id = body.split("frm_").nth(1).map(|rest| {
        rest.chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
    });
    let id = id.map(|id| format!("frm_{}", id.collect::<String>()));
    Script::ToolInput {
        call: "call_withdraw",
        tool: "request_user_input",
        arguments: serde_json::json!({"withdraw":id}),
    }
}

#[test]
fn a_withdrawal_and_a_stop_end_a_question_and_a_late_answer_conflicts() {
    let _journey = process_journey_custody();
    let scripts = vec![ask(), Script::ForRequest(withdraw), Script::Success];
    let journey = Journey::start("withdraw", scripts);
    let _attachment = journey.attend();
    journey.prompt();
    journey.rests_at(3);
    let told = returned(&journey, 3, "call_withdraw");
    assert_eq!(told["status"], "withdrawn", "{told}");
    let form = serde_json::json!({"id":told["question_id"]});
    assert_eq!(journey.status(&form), "cancelled");
    assert_eq!(journey.settle(&form, "reply", ANSWER), 409);
    journey.rests_at(3);
    journey.finish();

    let (script, [entered, release]) = held(reading());
    let journey = Journey::start("stop", vec![ask(), script]);
    let _attachment = journey.attend();
    journey.prompt();
    entered.wait();
    let form = journey.question();
    session_stop::stop(journey.address, &journey.session, "{}");
    assert!(journey.forms().is_empty());
    assert_eq!(journey.settle(&form, "reply", ANSWER), 409);
    release.wait();
    journey.rests_at(2);
    journey.finish();
}

/// A fork neither shows nor settles its parent's question, and cutting the
/// prompt that led to one ends it.
#[test]
fn a_fork_leaves_the_question_to_its_parent_and_a_rewind_withdraws_it() {
    let _journey = process_journey_custody();
    let scripts = vec![
        ask(),
        Script::Success,
        ask_as("call_again"),
        Script::Success,
    ];
    let journey = Journey::start("rewind", scripts);
    let _attachment = journey.attend();
    journey.prompt();
    journey.rests_at(2);
    let form = journey.question();
    let path = format!("/api/session/{}", journey.session);
    let fork = json(journey.address, "POST", &format!("{path}/fork"), "{}");
    let fork = fork["data"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no fork in {fork}"));
    let shown = json(
        journey.address,
        "GET",
        &format!("/api/session/{fork}/form"),
        "",
    );
    assert_eq!(shown["data"], serde_json::json!([]), "{shown}");
    let foreign = format!(
        "/api/session/{fork}/form/{}/reply",
        form["id"].as_str().unwrap_or_default()
    );
    assert_eq!(request(journey.address, "POST", &foreign, ANSWER).0, 404);
    assert_eq!(
        journey.forms(),
        std::slice::from_ref(&form),
        "the parent still asks"
    );

    let preview = format!("{path}/rewind/preview");
    let cut = json(journey.address, "POST", &preview, r#"{"prompts":1}"#);
    let cut = serde_json::json!({"messageID":cut["data"]["messageID"],"tip":cut["data"]["tip"]});
    let rewind = || {
        let path = format!("{path}/rewind");
        let done = json(journey.address, "POST", &path, &cut.to_string());
        done["data"]["committedSeq"].clone()
    };
    let committed = rewind();
    assert!(journey.forms().is_empty());
    assert_eq!(journey.status(&form), "cancelled");
    assert_eq!(journey.settle(&form, "reply", ANSWER), 409);
    journey.rests_at(2);

    // A client that lost the reply sends the same rewind again. What the
    // Session asked since is not of the history it cut.
    let _attachment = journey.attend();
    journey.prompt();
    journey.rests_at(4);
    let since = journey.question();
    assert_ne!(since["id"], form["id"]);
    assert_eq!(rewind(), committed);
    assert_eq!(journey.forms(), std::slice::from_ref(&since));
    journey.finish();
}

#[test]
fn a_question_and_an_undelivered_answer_survive_restart_and_a_waited_for_one_does_not(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let scripts = vec![
        ask(),
        Script::Success,
        ask(),
        Script::Success,
        Script::Success,
    ];
    let mut journey = Journey::start("restart", scripts);
    let attachment = journey.attend();
    journey.prompt();
    journey.rests_at(2);
    let form = journey.question();
    drop(attachment);
    journey.child.stop_after_witness(&journey.root);
    retain_abandoned_questions(&journey.root, &journey.session, &form)?;
    journey.child = spawn(&journey.root, journey.provider.address);
    journey.address = await_ready(&journey.root, &mut journey.child);
    // Only the question nobody's call waited for is still asked.
    assert_eq!(journey.forms(), std::slice::from_ref(&form));
    let waited = serde_json::json!({"id":"frm_abandoned_1"});
    assert_eq!(journey.status(&waited), "cancelled");
    assert_eq!(journey.settle(&waited, "reply", ANSWER), 409);
    let _attachment = journey.attend();
    // Answered after the restart, it wakes the Session, which asks again.
    assert_eq!(journey.settle(&form, "reply", ANSWER), 204);
    journey.rests_at(4);
    assert!(journey.appended(2, 3).contains("Violet"));

    // This answer commits, and the service ends before it wakes anybody.
    let form = journey.question();
    journey.child.stop_after_witness(&journey.root);
    record_answer(&journey.root, &journey.session, &form)?;
    journey.child = spawn(&journey.root, journey.provider.address);
    journey.address = await_ready(&journey.root, &mut journey.child);
    journey.rests_at(5);
    assert!(journey.appended(4, 5).contains("answered offline"));
    journey.restart();
    journey.rests_at(5);
    journey.finish();
    Ok(())
}

/// Settle `form` as a service does whose process ends right after the commit.
fn record_answer(
    root: &Path,
    session: &str,
    form: &serde_json::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_store::form::{service::Settlement, FormService};
    use grapt_store::{AggregateId, EventStore};
    let mut store = EventStore::open(&root.join("database.sqlite3"), "answer-fixture")?;
    let session: grapt_types::SessionId = session.parse()?;
    let question: grapt_types::FormId = form["id"].as_str().ok_or("question id")?.parse()?;
    let aggregate = AggregateId::Session(session.clone());
    store.elect_writer(&aggregate)?;
    let settlement = Settlement {
        event: &"evt_answered_offline".parse()?,
        form: &question,
        session: &session,
        answer: Some(&serde_json::json!({"color":"Violet","features":["Fast"]})),
        created_ms: 1,
    };
    FormService::settle_and_tell_on(&mut store, settlement, |tx, held| {
        let text = "answered offline";
        grapt_session::inbox::Inbox::record_question_within(tx, held, &session, &question, text, 1)
            .map(|_| ())
            .map_err(Box::<dyn std::error::Error>::from)
    })?;
    store.release_held_writer(&aggregate);
    Ok(())
}

/// The question observers have reached the Notification hook.
fn await_question_notification(log: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let wait = PollDeadline::new();
    loop {
        let events = match fs::read_to_string(log) {
            Ok(events) => events,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };
        if events.contains("Notification") {
            break;
        }
        assert!(wait.pending(), "question observers did not finish");
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// Attended questions reach the permission and waiting hooks and record a
/// Session-only grant.
fn assert_hook_events(
    log: &Path,
    mode: &str,
    address: SocketAddr,
    session: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let events = match fs::read_to_string(log) {
        Ok(events) => events,
        Err(error) if mode == "headless" && error.kind() == std::io::ErrorKind::NotFound => {
            String::new()
        }
        Err(error) => return Err(error.into()),
    };
    assert_eq!(events.contains("PermissionRequest"), mode != "headless");
    assert_eq!(events.contains("WaitingForInput"), mode != "headless");
    if mode != "headless" {
        let messages = json(
            address,
            "GET",
            &format!("/api/session/{session}/message"),
            "",
        );
        assert!(messages.to_string().contains("\"sessionOnly\":true"));
    }
    Ok(())
}

fn retain_abandoned_questions(
    root: &Path,
    session: &str,
    row: &serde_json::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    use grapt_store::form::{service::FormPresentation, FormService};
    use grapt_store::{AggregateId, EventStore};
    let mut store = EventStore::open(&root.join("database.sqlite3"), "ask-abandoned-fixture")?;
    let session: grapt_types::SessionId = session.parse()?;
    let aggregate = AggregateId::Session(session.clone());
    store.elect_writer(&aggregate)?;
    for index in 1..grapt_store::form::catalog::MAX_FORM_CATALOG_ROWS {
        let id = format!("frm_abandoned_{index}").parse()?;
        let event = format!("evt_abandoned_{index}").parse()?;
        FormService::create_presented_on(
            &mut store,
            &event,
            &id,
            &session,
            FormPresentation {
                title: "Abandoned question",
                fields: &row["fields"],
                // As a call that waits for its answer leaves it.
                metadata: Some(&serde_json::json!({"kind":"request_user_input"})),
            },
            0,
        )?;
        if index % 2 == 0 {
            let event = format!("evt_suspend_abandoned_{index}").parse()?;
            FormService::suspend_on(
                &mut store,
                &event,
                &id,
                grapt_types::FormSuspensionReason::ProcessLoss,
                0,
            )?;
        }
    }
    assert_eq!(
        grapt_store::form::catalog::pending_forms(&store)?.len(),
        grapt_store::form::catalog::MAX_FORM_CATALOG_ROWS
    );
    store.release_held_writer(&aggregate);
    Ok(())
}

fn question_hooks(root: &Path, mode: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let script = root.join("question-hook.py");
    let log = root.join("question-hooks.log");
    fs::write(
        &script,
        r#"import json, sys
event = json.load(sys.stdin)['hook_event_name']
with open(sys.argv[1], 'a', encoding='utf-8') as out:
    out.write(event + '\n')
if event == 'WaitingForInput':
    sys.exit(7)
if event == 'PermissionRequest':
    print(json.dumps({'hookSpecificOutput': {'hookEventName': event, 'decision': {'behavior': sys.argv[2]}}}))
else:
    print('{}')
"#,
    )?;
    let python = lifecycle_hooks::python()?;
    let invoke = format!(
        "{}'{}' -I '{}' '{}' '{}'",
        if cfg!(windows) { "& " } else { "" },
        python,
        script.display(),
        log.display(),
        if mode == "answer" { "deny" } else { "allow" }
    );
    let profile = root.join("grapt.jsonc");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&profile)?)?;
    for event in ["WaitingForInput", "PermissionRequest", "Notification"] {
        config["hooks"][event] = serde_json::json!([{
            "matcher":"request_user_input", "hooks":[{"type":"command", "command":invoke}]
        }]);
    }
    fs::write(profile, serde_json::to_vec(&config)?)?;
    Ok(log)
}
