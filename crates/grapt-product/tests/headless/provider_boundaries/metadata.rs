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
    let Script::Raw(body) = route.success() else {
        panic!("the wire fixture did not produce an SSE body");
    };
    let pace = Duration::from_secs(pace);
    let mut chunks = vec![(pace, heartbeat.to_vec()); 4];
    chunks.push((pace, body.into_bytes()));
    Script::TimedChunks(chunks)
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

/// A `/compact` ahead of the run's prompt gets `summary`. The run still ends
/// well, after that one summary call.
fn compacts(route: Route, summary: Script, bounds: [(&str, &str); 2]) {
    let scripts = vec![route.success(), summary, route.success()];
    let outcome = run_scoped("compacting", route, scripts, &bounds, |address, id| {
        manual_compaction::prompt(address, id, "msg_1", &"earlier words ".repeat(600));
        permission_residuals::wait_session_idle(address, id);
        json(address, "POST", &format!("/api/session/{id}/compact"), "{}");
    });
    let ended = (outcome.code, outcome.calls);
    assert_eq!(ended, (Some(0), 3), "{}", outcome.printed);
}

#[test]
fn pings_of_a_summary_outlast_the_quiet_polls_of_a_run() {
    let summary = answer_after(Route::Compatible, b": ping\n\n", 5);
    let bounds = [(QUIET_POLLS, "18"), (NO_OUTPUT, "60000")];
    compacts(Route::Compatible, summary, bounds);
}

#[test]
fn a_summary_held_open_ends_at_its_bound_and_is_not_called_again() {
    let (polls, pings) = ((QUIET_POLLS, "30"), Script::Forever(": ping\n\n"));
    compacts(Route::Responses, pings, [polls, (NO_OUTPUT, "4000")]);
    let output = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"more\"}}]}\n\n";
    let bounds = [polls, ("GRAPT_TESTKIT_ATTEMPT_MS", "4000")];
    compacts(Route::Compatible, Script::Forever(output), bounds);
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
        never_answers(route, Script::Forever(ping), bounds, "no model output");
    }
}

#[test]
fn silence_and_other_comments_end_at_the_quiet_polls() {
    let bounds = [(NO_OUTPUT, "60000"), (QUIET_POLLS, "6")];
    for script in [
        Script::StreamWithMissingTerminal,
        Script::Forever(": still here\n\n"),
    ] {
        never_answers(Route::Responses, script, bounds, "consecutive quiet polls");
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
