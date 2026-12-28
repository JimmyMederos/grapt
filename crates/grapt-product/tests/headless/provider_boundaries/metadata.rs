//! Optional provider metadata cannot reject otherwise valid content.
use super::*;

fn assert_ordinary_answer(outcome: Outcome) {
    assert!(outcome.completed(), "{}", outcome.history);
    assert_eq!(outcome.calls, 1);
    assert!(outcome.history.to_string().contains("ordinary answer"));
    outcome.assert_no_tools();
}

#[test]
fn additive_unknown_event_preserves_completion_across_routes() {
    for (route, label) in ROUTES {
        let mut frames = vec![value!({"type":"future_additive_event","extension":true})];
        frames.extend(route.text(value!("ordinary answer")));
        assert_ordinary_answer(run(
            &format!("{label}-additive-event"),
            route,
            vec![route.completed(frames)],
        ));
    }
}

#[test]
fn extra_fields_preserve_completion_across_routes() {
    for (route, label) in ROUTES {
        let mut frames = route.text(value!("ordinary answer"));
        for frame in &mut frames {
            frame["future_extension"] = value!({"revision":2});
            match route {
                Route::Responses => (),
                Route::Compatible => {
                    frame["choices"][0]["future_choice"] = value!(true);
                    frame["choices"][0]["delta"]["future_delta"] = value!(true);
                }
                Route::Anthropic => {
                    if frame.get("delta").is_some() {
                        frame["delta"]["future_delta"] = value!(true);
                    }
                }
            }
        }
        assert_ordinary_answer(run(
            &format!("{label}-extra-fields"),
            route,
            vec![route.completed(frames)],
        ));
    }
}

#[test]
fn malformed_optional_usage_preserves_completion_across_routes() {
    for (route, label) in ROUTES {
        let mut frames = route.text(value!("ordinary answer"));
        let script = match route {
            Route::Responses => {
                frames.extend([
                    value!({"type":"response.output_text.done"}),
                    value!({"type":"response.completed","response":{"usage":{
                        "input_tokens":"unknown","output_tokens":1,"total_tokens":2}}}),
                ]);
                raw(frames)
            }
            Route::Compatible => {
                frames.push(value!({"choices":[],"usage":{"prompt_tokens":"unknown"}}));
                route.completed(frames)
            }
            Route::Anthropic => {
                frames.push(value!({"type":"message_delta","usage":{"output_tokens":"unknown"}}));
                route.completed(frames)
            }
        };
        assert_ordinary_answer(run(
            &format!("{label}-malformed-usage"),
            route,
            vec![script],
        ));
    }
}

#[test]
fn anthropic_escaped_thinking_over_the_replay_bound_is_refused_before_commit() {
    let bound = grapt_provider::MAX_CODEX_TOOL_TEXT_BYTES;
    let thinking = format!("\"\n{}", "\0".repeat(bound / 6 + 1024));
    assert!(thinking.len() < bound);
    assert!(value!(thinking).to_string().len() > bound);
    let script = context_quality::anthropic_thinking(&thinking, "fixture-signature");
    let outcome = run("oversized-thinking-replay", Route::Anthropic, vec![script]);
    assert!(outcome.failed(), "oversized thinking must fail the run");
    assert_eq!(outcome.calls, 1);
    assert!(outcome
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .flat_map(|content| content.items())
        .all(|item| !matches!(item.item.kind(), grapt_types::ContentKind::Opaque)));
}

const QUIET_POLLS: &str = "GRAPT_TESTKIT_QUIET_POLLS";
const NO_OUTPUT: &str = "GRAPT_TESTKIT_NO_OUTPUT_MS";

/// Four keep-alives at this pace, then the answer.
fn answer_after(route: Route, heartbeat: &[u8], pace: u64) -> Script {
    answer_after_each(route, vec![heartbeat.to_vec(); 4], pace)
}

/// These chunks at this pace, then the answer.
fn answer_after_each(route: Route, chunks: Vec<Vec<u8>>, pace: u64) -> Script {
    let Script::Raw(body) = route.success() else {
        panic!("the wire fixture did not produce an SSE body");
    };
    let chunks = chunks.into_iter().chain([body.into_bytes()]);
    let pace = Duration::from_secs(pace);
    Script::TimedChunks(chunks.map(|chunk| (pace, chunk)).collect())
}

/// Half a minute of reasoning of which the provider shows nothing.
fn hides_its_reasoning(route: Route) -> Script {
    let details = value!([{"type":"reasoning.encrypted","data":"opaque"}]);
    let chunk = |delta: Value| value!({"choices":[{"index":0,"delta":delta}]});
    let thinking = |delta: Value| value!({"type":"content_block_delta","index":0,"delta":delta});
    let blank = || thinking(value!({"type":"thinking_delta","thinking":""}));
    let signed = || thinking(value!({"type":"signature_delta","signature":"c2ln"}));
    let part = |kind: &str| value!({"type":format!("response.reasoning_{kind}"),"item_id":"rs_1"});
    let frames = match route {
        Route::Anthropic => [
            value!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            blank(),
            blank(),
            signed(),
            signed(),
            value!({"type":"content_block_stop","index":0}),
        ],
        Route::Responses => [
            value!({"type":"response.output_item.added","item":{"type":"reasoning","id":"rs_1"}}),
            part("summary_part.added"),
            part("summary_text.delta"),
            part("summary_text.done"),
            part("summary_part.done"),
            value!({"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","summary":[]}}),
        ],
        Route::Compatible => {
            let blank = || chunk(value!({"content":"","reasoning":""}));
            let opaque = || chunk(value!({"reasoning_details":details}));
            [blank(), blank(), opaque(), opaque(), opaque(), blank()]
        }
    };
    let chunks = frames.map(|frame| format!("data: {frame}\n\n").into_bytes());
    answer_after_each(route, chunks.into(), 5)
}

/// Shorter than that reasoning takes, longer than two of its events.
const HIDDEN: [(&str, &str); 2] = [(QUIET_POLLS, "20"), (NO_OUTPUT, "15000")];

fn hidden_reasoning_outlasts_both_bounds(route: Route) {
    let scripts = vec![hides_its_reasoning(route)];
    assert_ordinary_answer(run_scoped("hidden", route, scripts, &HIDDEN, |_, _| ()));
}

#[test]
fn anthropic_blank_thinking_outlasts_the_quiet_and_no_output_bounds() {
    hidden_reasoning_outlasts_both_bounds(Route::Anthropic);
}

#[test]
fn responses_empty_summaries_outlast_the_quiet_and_no_output_bounds() {
    hidden_reasoning_outlasts_both_bounds(Route::Responses);
}

#[test]
fn compatible_opaque_reasoning_outlasts_the_quiet_and_no_output_bounds() {
    hidden_reasoning_outlasts_both_bounds(Route::Compatible);
}

/// `grapt run` waits for that answer although it allows fewer quiet polls than
/// the whole wait takes.
fn heartbeats_keep_a_run_alive(route: Route, heartbeat: &[u8], pace: u64, quiet_polls: &str) {
    let scripts = vec![answer_after(route, heartbeat, pace), route.success()];
    let bounds = [(QUIET_POLLS, quiet_polls)];
    assert_ordinary_answer(run_scoped("keep-alive", route, scripts, &bounds, |_, _| ()));
}

#[test]
fn sse_comment_pings_keep_a_65_second_stream_alive() {
    heartbeats_keep_a_run_alive(Route::Responses, b": ping\r\n\r\n", 13, "30");
}

#[test]
fn anthropic_json_pings_keep_a_65_second_stream_alive() {
    heartbeats_keep_a_run_alive(Route::Anthropic, b"data: {\"type\":\"ping\"}\n\n", 13, "30");
}

#[test]
fn pings_outlast_the_quiet_polls_of_a_run() {
    heartbeats_keep_a_run_alive(Route::Compatible, b": ping\n\n", 5, "18");
    heartbeats_keep_a_run_alive(Route::Anthropic, b"data: {\"type\":\"ping\"}\n\n", 5, "18");
}

const PING: &str = ": ping\n\n";
const HELD: [(&str, &str); 2] = [(QUIET_POLLS, "30"), (NO_OUTPUT, "4000")];

/// A run in a Session with two long answered prompts, and then a `/compact` when
/// `manual`. Quotes are twice as long encoded, so the provider can refuse as too
/// long what admission let through.
fn compacts(
    route: Route,
    manual: bool,
    scripts: Vec<Script>,
    bounds: [(&str, &str); 2],
) -> Outcome {
    run_scoped("compacting", route, scripts, &bounds, |address, id| {
        for input in ["msg_1", "msg_2"] {
            prompt(address, id, input, &"\"".repeat(17_500));
            permission_residuals::wait_session_idle(address, id);
        }
        if manual {
            json(address, "POST", &format!("/api/session/{id}/compact"), "{}");
        }
    })
}

/// The run was answered after the one call `summary` took.
fn compacts_once(route: Route, summary: Script, bounds: [(&str, &str); 2]) {
    let (first, second) = (route.success(), route.success());
    let scripts = vec![first, second, summary, route.success()];
    let outcome = compacts(route, true, scripts, bounds);
    let ended = (outcome.code, outcome.calls);
    assert_eq!(ended, (Some(0), 4), "{}", outcome.printed);
}

#[test]
fn pings_of_a_summary_outlast_the_quiet_polls_of_a_run() {
    let summary = answer_after(Route::Compatible, b": ping\n\n", 5);
    let bounds = [(QUIET_POLLS, "18"), (NO_OUTPUT, "60000")];
    compacts_once(Route::Compatible, summary, bounds);
}

#[test]
fn hidden_reasoning_of_a_summary_outlasts_both_bounds() {
    let summary = hides_its_reasoning(Route::Compatible);
    compacts_once(Route::Compatible, summary, HIDDEN);
}

#[test]
fn a_summary_held_open_ends_at_its_bound_and_is_not_called_again() {
    compacts_once(Route::Responses, Script::Forever("", PING), HELD);
    let output = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"more\"}}]}\n\n";
    let bounds = [HELD[0], ("GRAPT_TESTKIT_ATTEMPT_MS", "4000")];
    compacts_once(Route::Compatible, Script::Forever("", output), bounds);
}

/// The refused body leaves no room for a provider compaction, so none is sent
/// and Grapt's own summary follows, whatever became of the earlier one.
#[test]
fn a_held_compaction_does_not_stop_a_later_summary() {
    let answer = || Route::Responses.success();
    let (status, body) = (413, "");
    let refused = Script::Refused { status, body };
    let held = Script::Forever("", PING);
    let scripts = vec![answer(), answer(), held, refused, answer(), answer()];
    let outcome = compacts(Route::Responses, true, scripts, HELD);
    let ended = (outcome.code, outcome.calls);
    assert_eq!(ended, (Some(0), 6), "{}", outcome.printed);
}

/// Without reported usage, the refusal of so large a request means a full window
/// and its summary is warm. The tool call that opens one is no answer once the
/// provider then holds it.
#[test]
fn an_overflow_summary_held_after_a_tool_call_is_not_called_again() {
    let answer = || {
        raw(vec![
            value!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            value!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}),
            value!({"type":"content_block_stop","index":0}),
            value!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            value!({"type":"message_stop"}),
        ])
    };
    let body = r#"{"error":{"type":"invalid_request_error","message":"prompt is too long"}}"#;
    let refused = Script::Refused { status: 400, body };
    let call = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\",\"input\":{}}}\n\n";
    let held = Script::Forever(call, "data: {\"type\":\"ping\"}\n\n");
    let scripts = vec![answer(), answer(), refused, held, answer()];
    let outcome = compacts(Route::Anthropic, false, scripts, HELD);
    let ended = (outcome.code, outcome.calls);
    // The fifth request resumes coding after the checkpoint.
    assert_eq!(ended, (Some(0), 5), "{}", outcome.printed);
}

fn never_answers(route: Route, script: Script, bounds: [(&str, &str); 2], reason: &str) {
    let outcome = run_scoped("never-answers", route, vec![script], &bounds, |_, _| ());
    assert_eq!((outcome.code, outcome.calls), (Some(12), 1));
    assert!(outcome.printed.contains(reason), "{}", outcome.printed);
}

#[test]
fn pings_alone_end_at_the_no_output_bound_and_are_not_retried() {
    let bounds = [(NO_OUTPUT, "4000"), (QUIET_POLLS, "30")];
    for (route, ping) in [
        (Route::Compatible, ": ping\n\n"),
        (Route::Anthropic, "data: {\"type\":\"ping\"}\n\n"),
    ] {
        never_answers(route, Script::Forever("", ping), bounds, "no model output");
    }
}

/// Neither a status event nor a ping inside an open thinking block is progress.
#[test]
fn an_open_reply_that_only_pings_ends_at_the_no_output_bound() {
    let bounds = [(NO_OUTPUT, "4000"), (QUIET_POLLS, "30")];
    let thinking = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"\"}}\n\n";
    let status = "data: {\"type\":\"response.in_progress\"}\n\n";
    for (route, first, ping) in [
        (Route::Anthropic, thinking, "data: {\"type\":\"ping\"}\n\n"),
        (Route::Responses, status, status),
    ] {
        never_answers(
            route,
            Script::Forever(first, ping),
            bounds,
            "no model output",
        );
    }
}

#[test]
fn silence_and_other_comments_end_at_the_provider_bound() {
    let bounds = [(NO_OUTPUT, "4000"), (QUIET_POLLS, "2")];
    for script in [
        Script::StreamWithMissingTerminal,
        Script::Forever("", ": still here\n\n"),
    ] {
        never_answers(Route::Responses, script, bounds, "no model output");
    }
}

/// A provider that sends a large tool call whole is silent after its first
/// finished item, and that Step can no longer be retried.
#[test]
fn a_65_second_silence_after_finished_text_completes() {
    let Script::Raw(body) = Route::Responses.success() else {
        panic!("the wire fixture did not produce an SSE body");
    };
    let done = "{\"type\":\"response.output_text.done\"}\n\n";
    let split = body
        .find(done)
        .unwrap_or_else(|| panic!("no finished text in {body}"))
        + done.len();
    let (finished, rest) = body.split_at(split);
    let outcome = run(
        "silence-after-text",
        Route::Responses,
        vec![Script::TimedChunks(vec![
            (Duration::ZERO, finished.as_bytes().to_vec()),
            (Duration::from_secs(65), rest.as_bytes().to_vec()),
        ])],
    );
    assert_ordinary_answer(outcome);
}
