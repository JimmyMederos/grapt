//! What a question may not do: outlive a client that ends with its turn, pass
//! its turn's limits, or pile up; and what a withdrawal refuses.
use super::*;

/// A client that settles every question before its turn ends holds the call.
/// However late it declines, nothing is left to start another turn.
#[test]
fn a_client_that_ends_with_its_turn_declines_within_it() {
    let _journey = process_journey_custody();
    let journey = Journey::start("one-prompt", vec![ask(), Script::Success]);
    let input = "msg_one_prompt";
    let attachment = approval::Attachment::open_for(journey.address, &journey.session, input);
    journey.send(&serde_json::json!({"id":input, "text":"ask my preferences"}));
    let form = journey.question();
    assert_eq!(form["metadata"]["delivery"], serde_json::Value::Null);
    thread::sleep(Duration::from_millis(400));
    assert_eq!(journey.calls(), 1, "the turn went on without the answer");
    assert_eq!(journey.settle(&form, "cancel", "{}"), 204);
    journey.rests_at(2);
    let told = returned(&journey, 2, "call_question");
    assert_eq!(told["status"], "declined", "{told}");
    // Its cancellation again, long after the turn ended.
    drop(attachment);
    assert_eq!(journey.settle(&form, "cancel", "{}"), 409);
    journey.rests_at(2);
    assert!(!journey.input(2).iter().any(|item| {
        let item = item.to_string();
        item.contains("your question frm_")
    }));
    journey.finish();
}

/// The answer comes while the turn writes the last response its limit allows.
/// It starts no Step past the limit, and the next prompt reads it.
#[test]
fn an_answer_during_the_last_allowed_step_does_not_pass_the_limit() {
    let _journey = process_journey_custody();
    for (cap, calls) in [(2, 2), (3, 3)] {
        let (script, [entered, release]) = held(success_body());
        let scripts = vec![ask(), script, Script::Success, Script::Success];
        let journey = Journey::start("last-step", scripts);
        let _attachment = journey.attend();
        journey.send(&serde_json::json!({"text":"ask my preferences",
            "metadata":{"maxSteps":cap}}));
        entered.wait();
        assert_eq!(journey.settle(&journey.question(), "reply", ANSWER), 204);
        release.wait();
        journey.rests_at(calls);
        if cap == 2 {
            journey.prompt();
            journey.rests_at(3);
        }
        assert_eq!(journey.appended(2, 3).matches("Violet").count(), 1);
        journey.finish();
    }
}

/// One final response, as `Script::Success` gives.
fn success_body() -> String {
    [
        serde_json::json!({"type":"response.output_item.done","item":{"type":"message",
            "id":"msg_last","role":"assistant","content":[{"type":"output_text","text":"done"}]}}),
        serde_json::json!({"type":"response.completed","response":{"usage":{
            "input_tokens":2,"output_tokens":1,"total_tokens":3}}}),
    ]
    .iter()
    .map(|event| format!("data: {event}\n\n"))
    .collect()
}

#[test]
fn a_session_keeps_eight_questions_open_and_they_outlive_their_client() {
    let _journey = process_journey_custody();
    let calls = [
        "call_1", "call_2", "call_3", "call_4", "call_5", "call_6", "call_7", "call_8", "call_9",
    ];
    let mut scripts: Vec<_> = calls.map(ask_as).into();
    scripts.extend([Script::Success, Script::Success]);
    let journey = Journey::start("eight", scripts);
    let attachment = journey.attend();
    journey.prompt();
    journey.rests_at(10);
    let open = journey.forms();
    assert_eq!(open.len(), 8);
    let refused = output(&journey, 10, "call_9");
    assert!(refused.contains("8 open questions"), "{refused}");
    // The only client leaves, and another answers from elsewhere.
    drop(attachment);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(journey.forms(), open);
    assert_eq!(journey.settle(&open[0], "reply", ANSWER), 204);
    journey.rests_at(11);
    assert!(journey.appended(10, 11).contains("Violet"));
    assert_eq!(journey.forms(), open[1..]);
    journey.finish();
}

fn withdrawing(call: &'static str, id: &str) -> Script {
    Script::ToolInput {
        call,
        tool: "request_user_input",
        arguments: serde_json::json!({"withdraw":id}),
    }
}

/// Only an open question of the Session's own is withdrawn, and only by a call
/// that does nothing else. One that was answered stays answered.
#[test]
fn a_withdrawal_reaches_only_an_open_question_of_its_own_session(
) -> Result<(), Box<dyn std::error::Error>> {
    let _journey = process_journey_custody();
    let (script, [entered, release]) = held(skill_activation::tool_call(
        "call_foreign",
        "request_user_input",
        serde_json::json!({"withdraw":"frm_foreign"}),
    ));
    let both = Script::ToolInput {
        call: "call_both",
        tool: "request_user_input",
        arguments: serde_json::json!({"withdraw":"frm_foreign","questions":[
            {"id":"color","header":"Color","question":"Which color?","options":[
                {"label":"Blue","description":"Cool"},{"label":"Red","description":"Warm"}]}]}),
    };
    let scripts = vec![
        ask(),
        script,
        withdrawing("call_unknown", "frm_unknown"),
        withdrawing("call_waited", "frm_waited"),
        both,
        Script::ForRequest(withdraw),
        Script::Success,
    ];
    let mut journey = Journey::start("withdraw-edges", scripts);
    let other = create(journey.address);
    journey.child.stop_after_witness(&journey.root);
    recovery::plant(&journey.root, &other, "frm_foreign", true)?;
    recovery::plant(&journey.root, &journey.session, "frm_waited", false)?;
    journey.child = spawn(&journey.root, journey.provider.address);
    journey.address = await_ready(&journey.root, &mut journey.child);
    let _attachment = journey.attend();
    journey.prompt();
    entered.wait();
    let form = journey.question();
    assert_eq!(journey.settle(&form, "reply", ANSWER), 204);
    release.wait();
    journey.rests_at(7);
    for (call, id) in [
        ("call_foreign", "frm_foreign"),
        ("call_unknown", "frm_unknown"),
        ("call_waited", "frm_waited"),
    ] {
        let refused = output(&journey, 7, call);
        assert!(
            refused.contains("no question") && refused.contains(id),
            "{refused}"
        );
    }
    let refused = output(&journey, 7, "call_both");
    assert!(refused.contains("not both"), "{refused}");
    let told = returned(&journey, 7, "call_withdraw");
    assert_eq!(told["status"], "already_settled", "{told}");
    assert_eq!(journey.appended(2, 7).matches("Violet").count(), 1);
    let foreign = format!("/api/session/{other}/form");
    let kept = json(journey.address, "GET", &foreign, "");
    assert_eq!(kept["data"].as_array().map(Vec::len), Some(1), "{kept}");
    journey.finish();
    Ok(())
}
