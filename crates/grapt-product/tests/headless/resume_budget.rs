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
}

const TURN: Turn = Turn {
    priced: true,
    limit: LIMIT,
    delegates: false,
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
        let delegation = if turn.delegates {
            delegation.to_vec()
        } else {
            Vec::new()
        };
        delegation
            .into_iter()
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
    json(
        address,
        "POST",
        &format!("/api/session/{session}/prompt"),
        &serde_json::json!({"id":"msg_budget_turn","text":"continue the work",
            "delivery":"queue","resume":true,"maxBudgetUsd":turn.limit})
        .to_string(),
    );
    let entered = journey.workspace.join(".held-entered1");
    answering(address, &session, "the held call", || entered.exists());
    journey.child.stop_after_witness(&journey.service);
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
    restarted.stop_after_witness(&journey.service);
    process_fixture::cleanup(&journey.workspace);
    process_fixture::cleanup(&journey.service);
}

#[cfg(target_os = "linux")]
#[test]
fn an_unreadable_spend_keeps_a_budgeted_turn_from_resuming() {
    let _custody = process_journey_custody();
    let (journey, mut restarted, address) = interrupted_under_budget(
        "resume-budget-unread",
        Turn {
            priced: false,
            ..TURN
        },
    );
    let session = journey.session.clone();
    let message = refused(address, &session, UNVERIFIABLE);
    assert!(
        message.contains(UNVERIFIABLE) && message.contains("follow-up"),
        "no refusal names the unreadable spend: {message:?}"
    );
    assert_eq!(
        journey.provider.calls.load(Ordering::SeqCst),
        1,
        "a turn resumed without its USD limit"
    );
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
    restarted.stop_after_witness(&journey.service);
    process_fixture::cleanup(&journey.workspace);
    process_fixture::cleanup(&journey.service);
}
