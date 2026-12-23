//! A helper's report reaches a parent that already went idle, whole or with
//! its omission named, and starts no turn its user stopped.
use super::followups::{executions, settled};
use super::*;

const CONCLUSION: &str = "CONCLUSION: the lease is released twice";

/// Wait for the provider request that carries `count` helper results.
fn delivered(provider: &ProviderFixture, count: usize) -> Vec<String> {
    let wait = PollDeadline::new();
    while wait.pending() {
        let bodies = locked(&provider.bodies).clone();
        let mail = bodies.iter().map(|body| result_mail(body));
        if let Some(found) = mail.into_iter().find(|mail| mail.len() == count) {
            return found;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("no request carried {count} helper results ({wait})");
}

#[test]
fn a_helper_that_finishes_after_its_parent_went_idle_wakes_it_once() {
    let _journey = process_journey_custody();
    let pair = RunningPair::start("idle-parent-wake");
    pair.parent_release.release();
    permission_residuals::wait_session_idle(pair.address, &pair.parent);
    assert_eq!(executions(&pair.root, &pair.parent), 1);
    pair.provider.append(vec![Script::Success]);
    pair.child_release.release();
    assert_eq!(delivered(&pair.provider, 1).len(), 1);
    permission_residuals::wait_session_idle(pair.address, &pair.parent);
    // The woken turn's own end asks again, and finds nothing left to read.
    thread::sleep(Duration::from_millis(300));
    assert_eq!(executions(&pair.root, &pair.parent), 2);
    let path = format!("/api/session/{}/message", pair.parent);
    let history = json(pair.address, "GET", &path, "");
    let prompts = history["data"].as_array().into_iter().flatten();
    assert_eq!(prompts.filter(|row| row["type"] == "user").count(), 1);
    pair.finish();
}

/// A helper's answer: `text` as one event stream.
fn report(text: &str) -> Script {
    let events = [
        serde_json::json!({"type":"response.output_text.delta","delta":text}),
        serde_json::json!({"type":"response.output_text.done"}),
        serde_json::json!({"type":"response.completed","response":{"usage":{
            "input_tokens":10,"output_tokens":10,"total_tokens":20}}}),
    ];
    Script::Raw(events.map(|event| format!("data: {event}\n\n")).concat())
}

fn long_report(body: &str) -> Script {
    match body.contains("function_call_output") {
        true => Script::Success,
        false => report(&format!("{}{CONCLUSION}", "evidence ".repeat(1_000))),
    }
}

fn oversized_report(body: &str) -> Script {
    match body.contains("function_call_output") {
        true => Script::Success,
        false => report(&format!(
            "OPENING {}{CONCLUSION}",
            "\u{2603}".repeat(20_000)
        )),
    }
}

/// The one report `select`'s helper hands its parent, and the helper's id.
fn handed_over(label: &str, select: fn(&str) -> Script) -> (String, String) {
    let root = root(label);
    prepare(&root, 200_000);
    attended(&root);
    let provider = ProviderFixture::start(vec![
        Script::ToolInput {
            call: "call_reporter",
            tool: "spawn_agent",
            arguments: serde_json::json!({"task_name":"reporter","message":"report at length",
                "fork_turns":"none"}),
        },
        Script::ForRequest(select),
        Script::ForRequest(select),
        Script::Success,
    ]);
    let mut process = spawn(&root, provider.address);
    let address = await_ready(&root, &mut process);
    let _approver = approval::Attachment::open(address, "*");
    let parent = create(address);
    start_prompt(address, &parent, "call_reporter");
    let mail = delivered(&provider, 1).remove(0);
    let child = tool(&provider, "call_reporter")["agent_id"].to_string();
    permission_residuals::wait_session_idle(address, &parent);
    process.stop_after_witness(&root);
    drop(process);
    process_fixture::cleanup(&root);
    (mail, child.trim_matches('"').to_owned())
}

#[test]
fn a_long_report_keeps_its_conclusion_and_names_what_was_left_out() {
    let _journey = process_journey_custody();
    let (mail, _) = handed_over("helper-long-report", long_report);
    assert!(mail.contains(CONCLUSION), "{mail}");
    assert!(!mail.contains("truncated"), "{mail}");
    assert_eq!(mail.matches("evidence ").count(), 1_000);

    let (mail, child) = handed_over("helper-oversized-report", oversized_report);
    assert!(mail.contains("OPENING") && mail.contains(CONCLUSION));
    let kept = mail.matches('\u{2603}').count();
    let total = 60_008 + CONCLUSION.len();
    let note = format!(
        "[... truncated {} of {total} bytes here; the full report is in child session {child} ...]",
        (20_000 - kept) * 3
    );
    assert!(mail.contains(&note), "{note} is not in {mail}");
}

#[test]
fn a_stopped_parent_is_not_woken_by_its_helper() {
    let _journey = process_journey_custody();
    let pair = RunningPair::start("stopped-parent-wake");
    let path = format!("/api/session/{}/interrupt", pair.parent);
    assert_eq!(request(pair.address, "POST", &path, "{}").0, 204);
    permission_residuals::wait_session_idle(pair.address, &pair.parent);
    pair.parent_disconnect.store(true, Ordering::SeqCst);
    let calls = pair.provider.calls.load(Ordering::SeqCst);
    pair.child_release.release();
    settled(&pair.root, &pair.child, 1);
    permission_residuals::wait_session_idle(pair.address, &pair.child);
    thread::sleep(Duration::from_millis(600));
    assert_eq!(executions(&pair.root, &pair.parent), 1);
    assert_eq!(pair.provider.calls.load(Ordering::SeqCst), calls);
    // Its user's next prompt still reads the result.
    pair.provider.append(vec![Script::Success]);
    let path = format!("/api/session/{}/prompt", pair.parent);
    json(pair.address, "POST", &path, r#"{"text":"go on"}"#);
    assert_eq!(delivered(&pair.provider, 1).len(), 1);
    permission_residuals::wait_session_idle(pair.address, &pair.parent);
    pair.finish();
}
