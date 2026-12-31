//! Background turns whose events were lost, cut short, or could be anybody's:
//! what the client is then shown, asked and allowed to stop.
use super::acp_close::{start, start_buffered, Acp, BOUND, WINDOW};
use super::acp_woken::*;
use super::event_stream::connected;
use super::*;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

const RECORD: &str = "msg_shell_result_1";
/// Long enough for the client to act on what it was last sent.
const SETTLED: Duration = Duration::from_millis(200);

/// A window that the service ends right after `events`.
fn ending_window(events: String) -> Script {
    Script::sse("GET", &WINDOW[4..], &(connected() + &events))
}

fn read(seq: u64, input: &str) -> String {
    event("session.input.promoted", seq, json!({ "inputID": input }))
}

fn succeeded(seq: u64) -> String {
    event("session.execution.succeeded", seq, json!({}))
}

fn idle() -> Script {
    Script::json("GET", "/api/session/active", 200, r#"{"data":{}}"#)
}

/// Pending approvals: each an id, and the input it names, if any.
fn pending(asks: &[(&str, Option<&str>)]) -> Script {
    let asks = asks.iter().map(|(id, input)| {
        let mut ask = json!({"id":id,"status":"pending","action":"edit","resources":["a.txt"]});
        if let Some(input) = input {
            ask["source"] = json!({"messageID":input,"callID":"call_1"});
        }
        ask
    });
    let body = json!({"data":asks.collect::<Vec<_>>()}).to_string();
    Script::json("GET", "/api/session/ses_1/permission", 200, &body)
}

fn synthetic(input: &str) -> Value {
    json!({"type":"synthetic","id":input})
}

fn answer(message: &str, text: &str) -> Value {
    json!({"type":"assistant","id":message,"content":[{"type":"text","text":text}]})
}

fn replied(ask: &str) -> Script {
    let path = format!("/api/session/ses_1/permission/{ask}/reply");
    Script::status("POST", path, 204).expect_json(json!({"reply":"once"}))
}

async fn allow(acp: &mut Acp, ask: &Value) -> TestResult {
    let once = json!({"outcome":{"outcome":"selected","optionId":"once"}});
    let answer = json!({"jsonrpc":"2.0","id":ask["id"],"result":once});
    write_rpc(&mut acp.input, answer).await
}

async fn cancel(acp: &mut Acp) -> TestResult {
    let cancel = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"ses_1"}});
    write_rpc(&mut acp.input, cancel).await
}

async fn answered(signal: &Notify) -> TestResult {
    tokio::time::timeout(BOUND, signal.notified()).await?;
    tokio::time::sleep(SETTLED).await;
    Ok(())
}

/// Everything the client was sent up to the reply to a request made now.
async fn so_far(acp: &mut Acp) -> TestResult<Vec<Value>> {
    let request = json!({"jsonrpc":"2.0","id":4,"method":"unknown"});
    write_rpc(&mut acp.input, request).await?;
    let mut seen = frames(acp, 4.into()).await?;
    seen.pop();
    Ok(seen)
}

/// A Session attached while its background turn waits for an approval says
/// only that it is busy. The approval is asked; one that names no tool call's
/// turn is left to whoever it is for.
#[tokio::test]
async fn a_cold_attach_asks_what_a_running_background_turn_waits_for() -> TestResult {
    let root = Scratch::new("acp-woken-cold")?;
    let approved = Arc::new(Notify::new());
    let busy = event("session.status", 1, json!({"status":{"type":"busy"}}));
    let done = Arc::new(Notify::new());
    let rows = json!([
        synthetic("msg_shell_result_2"),
        synthetic(RECORD),
        synthetic(WAKE),
    ]);
    let after = vec![
        window(busy).defer_sse(approved.clone(), succeeded(9)),
        running(Some(RECORD)),
        pending(&[
            ("per_0", None),
            ("per_1", Some("msg_shell_result_2")),
            ("per_2", Some(WAKE)),
        ]),
        // One that names what joined the turn is its own; an earlier turn's
        // is not.
        history(rows.clone()),
        history(rows.clone()),
        running(Some(RECORD)),
        replied("per_1").signal_response(approved),
        history(rows),
        idle().signal_response(done.clone()),
    ];
    let mut acp = start(&root, after).await?;
    let ask = frame(&mut acp).await?;
    assert_eq!(ask["method"], "session/request_permission", "{ask}");
    allow(&mut acp, &ask).await?;
    answered(&done).await?;
    // It ended: a stop would be unscripted.
    cancel(&mut acp).await?;
    assert_eq!(so_far(&mut acp).await?, Vec::<Value>::new());
    close(acp).await
}

/// The turn, then a second one, end while the window is gone. The new window
/// has nothing to tell of either: the rest of them comes from history, once,
/// and nothing is left for a cancel to stop.
#[tokio::test]
async fn turns_that_end_during_a_disconnect_are_shown_from_history() -> TestResult {
    let root = Scratch::new("acp-woken-missed")?;
    let later = "msg_question_wake_2";
    let rows = json!([
        answer("msg_2", "second"),
        synthetic(later),
        answer("msg_1", "working, done"),
        synthetic(WAKE),
    ]);
    let after = vec![
        ending_window(promoted(1, WAKE) + &text(3, "msg_1", "working")),
        kind(WAKE, "synthetic"),
        history(json!([])),
        history(rows.clone()),
        idle(),
        history(rows.clone()),
        history(rows),
    ];
    let mut acp = start(&root, after).await?;
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(frame(&mut acp).await?);
    }
    assert_eq!(texts(&seen), ["working", ", done", "second"], "{seen:?}");
    tokio::time::sleep(SETTLED).await;
    cancel(&mut acp).await?;
    assert_eq!(so_far(&mut acp).await?, Vec::<Value>::new());
    close(acp).await
}

/// The window is replaced while a turn that a result's record opened waits
/// for approval, and a second result joins it meanwhile. It is still the same
/// turn: what was asked stays asked, only the new approval is added, and the
/// opener's own promotion, arriving late, starts nothing over.
#[tokio::test]
async fn a_reconnect_keeps_the_turn_its_answers_and_its_open_approvals() -> TestResult {
    let root = Scratch::new("acp-woken-reconnect")?;
    let (joined, replay) = ("msg_delivery_2", Arc::new(Notify::new()));
    let opened = promoted(1, RECORD) + &text(3, "msg_1", "working") + &asking(5, "msg_1", RECORD);
    let ended = Arc::new(Notify::new());
    let rows = json!([
        answer("msg_1", "working, done"),
        synthetic(joined),
        synthetic(RECORD),
        {"type":"user","id":"msg_other"},
    ]);
    let after = vec![
        ending_window(opened.clone()),
        kind(RECORD, "synthetic"),
        history(json!([])),
        window(String::new()).defer_sse(replay.clone(), opened),
        history(rows.clone()),
        running(Some(RECORD)),
        pending(&[("per_1", Some(RECORD)), ("per_2", Some(joined))]),
        running(Some(RECORD)),
        replied("per_1"),
        replied("per_2").signal_response(replay),
        Script::status("POST", "/api/session/ses_1/interrupt", 204)
            .expect_json(json!({"resumePending":true,"inputID":RECORD}))
            .signal_response(ended.clone()),
    ];
    let mut acp = start(&root, after).await?;
    let asked = "session/request_permission";
    let seen = frames(&mut acp, asked.into()).await?;
    assert_eq!(texts(&seen), ["working"], "{seen:?}");
    let first = seen.last().ok_or("no permission request")?.clone();
    let second = frame(&mut acp).await?;
    assert_eq!(second["method"], asked, "{second}");
    allow(&mut acp, &first).await?;
    tokio::time::sleep(SETTLED).await;
    allow(&mut acp, &second).await?;
    tokio::time::sleep(SETTLED).await;
    assert_eq!(so_far(&mut acp).await?, Vec::<Value>::new());
    cancel(&mut acp).await?;
    answered(&ended).await?;
    close(acp).await
}

/// An approval for an input nobody saw join the turn is asked only while the
/// service still calls the turn a background result's. Here another client's
/// prompt took it, and an approval for no tool call is nobody's.
#[tokio::test]
async fn an_approval_that_may_be_another_clients_is_not_asked_here() -> TestResult {
    let root = Scratch::new("acp-woken-scope")?;
    let sourceless = json!({"id":"per_0","action":"edit","resources":["a.txt"]});
    let woken = promoted(1, WAKE)
        + &text(3, "msg_1", "working")
        + &event("permission.asked", 5, sourceless)
        + &asking(6, "msg_2", "msg_other");
    let placed = Arc::new(Notify::new());
    let taken =
        json!([{"type":"user","id":"msg_other"}, answer("msg_1", "working"), synthetic(WAKE)]);
    let after = vec![
        window(woken),
        kind(WAKE, "synthetic"),
        history(json!([])),
        history(taken.clone()),
        running(None),
        history(taken),
        running(None).signal_response(placed.clone()),
    ];
    let mut acp = start(&root, after).await?;
    answered(&placed).await?;
    cancel(&mut acp).await?;
    let seen = so_far(&mut acp).await?;
    assert_eq!(texts(&seen), ["working"], "{seen:?}");
    let asked = |f: &&Value| f["method"] == "session/request_permission";
    assert_eq!(seen.iter().filter(asked).count(), 0, "{seen:?}");
    close(acp).await
}

/// A user's input that carries a wake's name opens nothing here. While the
/// service cannot say what a wake is, nothing is asked; once it can, the
/// approval that came meanwhile is.
#[tokio::test]
async fn a_wake_is_followed_only_once_history_calls_it_synthetic() -> TestResult {
    let root = Scratch::new("acp-woken-verified")?;
    let posing = "msg_shell_wake_posing";
    let events = promoted(1, posing)
        + &text(3, "msg_1", "theirs")
        + &asking(5, "msg_1", posing)
        + &succeeded(7)
        + &promoted(8, WAKE);
    let unknown = format!("/api/session/ses_1/message/{WAKE}");
    let after = vec![
        window(events),
        kind(posing, "user"),
        Script::json("GET", unknown, 400, r#"{"error":"unreadable"}"#),
        history(json!([synthetic(WAKE), {"type":"user","id":posing}])),
        running(Some(WAKE)),
        history(json!([])),
        pending(&[("per_1", Some(WAKE))]),
        running(Some(WAKE)),
        replied("per_1"),
    ];
    let mut acp = start(&root, after).await?;
    let seen = frames(&mut acp, "session/request_permission".into()).await?;
    assert_eq!(seen.len(), 1, "{seen:?}");
    allow(&mut acp, &seen[0]).await?;
    tokio::time::sleep(SETTLED).await;
    close(acp).await
}

/// A cancel stops the turn as soon as it is known to be a wake's, before the
/// notice that goes ahead of it was read.
#[tokio::test]
async fn a_cancel_stops_a_turn_that_is_still_opening() -> TestResult {
    let root = Scratch::new("acp-woken-opening")?;
    let (reading, answer) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let stopped = Arc::new(Notify::new());
    let after = vec![
        window(promoted(1, WAKE)),
        kind(WAKE, "synthetic"),
        history(json!([])).hold_response(reading.clone(), answer.clone()),
        Script::status("POST", "/api/session/ses_1/interrupt", 204)
            .expect_json(json!({"resumePending":true,"inputID":WAKE}))
            .signal_response(stopped.clone()),
    ];
    let mut acp = start(&root, after).await?;
    tokio::time::timeout(BOUND, reading.notified()).await?;
    cancel(&mut acp).await?;
    tokio::time::timeout(BOUND, stopped.notified()).await?;
    answer.notify_one();
    close(acp).await
}

/// A form another window answered first is settled: its turn goes on, and an
/// interrupt would be unscripted.
#[tokio::test]
async fn a_form_another_window_settled_does_not_stop_the_turn() -> TestResult {
    let root = Scratch::new("acp-woken-form")?;
    let form = json!({"form":{"id":"frm_1","sessionID":"ses_1"}});
    let events = promoted(1, WAKE) + &event("form.created", 3, form) + &text(4, "msg_1", "goes on");
    let settled = r#"{"_tag":"FormAlreadySettledError","message":"already settled"}"#;
    let after = vec![
        window(events),
        kind(WAKE, "synthetic"),
        history(json!([])),
        Script::json("POST", "/api/session/ses_1/form/frm_1/cancel", 409, settled),
    ];
    let mut acp = start(&root, after).await?;
    assert_eq!(texts(&[frame(&mut acp).await?]), ["goes on"]);
    close(acp).await
}

/// What the prompt's own stream holds once `input` was admitted.
fn own_turn() -> String {
    promoted(15, "msg_inp_1") + &text(17, "msg_3", "hello back") + &succeeded(19)
}

fn finished() -> Script {
    let path = "/api/session/ses_1/message/msg_3";
    Script::json("GET", path, 200, r#"{"data":{"finish":"stop"}}"#)
}

/// A prompt borrows the window after a result was read and before its run
/// says that it started: the stream goes along, so the turn is still shown.
#[tokio::test]
async fn a_prompt_keeps_the_stream_of_a_turn_about_to_open() -> TestResult {
    let root = Scratch::new("acp-woken-lent")?;
    let prompted = Arc::new(Notify::new());
    let first = promoted(1, WAKE) + &text(3, "msg_1", "first") + &succeeded(5) + &read(6, RECORD);
    let started = event(
        "session.execution.started",
        7,
        json!({"executionID":"exe_7"}),
    );
    let after = vec![
        window(first).defer_sse(
            prompted.clone(),
            started.clone() + &text(8, "msg_2", "second") + &admitted(10),
        ),
        kind(WAKE, "synthetic"),
        history(json!([])),
        Script::sse_chunks_open(
            "/api/event",
            vec![
                connected() + &started + &text(8, "msg_2", "second") + &admitted(10) + &own_turn(),
            ],
        ),
        Script::json("POST", PROMPT, 200, ADMITTED).signal_response(prompted),
        kind(RECORD, "synthetic"),
        history(json!([])),
        history(json!([])),
        finished(),
    ];
    let mut acp = start(&root, after).await?;
    assert_eq!(texts(&[frame(&mut acp).await?]), ["first"]);
    tokio::time::sleep(SETTLED).await;
    write_rpc(&mut acp.input, hello()).await?;
    let seen = frames(&mut acp, 3.into()).await?;
    assert_eq!(texts(&seen), ["second", "hello back"], "{seen:?}");
    close(acp).await
}

/// The woken turn's stream breaks before it reaches the prompt's admission,
/// and in the second case the prompt's own does too. Neither repeats nor
/// loses anything: what was not shown comes from history, and a stream that
/// was not read up to the admission is replaced.
#[tokio::test]
async fn a_hand_over_that_breaks_is_recovered_from_history() -> TestResult {
    for own_breaks in [false, true] {
        let root = Scratch::new("acp-woken-hand-over")?;
        let (prompted, replaced) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let breaks = Arc::new(Notify::new());
        let broken = "event: message\r\ndata: {broken\r\n\r\n".to_owned();
        let rows = json!([answer("msg_1", "working still"), synthetic(WAKE)]);
        let taken = json!([{"type":"user","id":"msg_inp_1"},
            answer("msg_1", "working still"), synthetic(WAKE)]);
        let mut after = vec![
            window(promoted(1, WAKE) + &text(3, "msg_1", "working"))
                .defer_sse(prompted.clone(), broken.clone()),
            kind(WAKE, "synthetic"),
            history(json!([])),
            Script::json("POST", PROMPT, 200, ADMITTED).signal_response(prompted),
        ];
        let shown = connected() + &text(10, "msg_1", " still");
        if own_breaks {
            after.extend([
                Script::sse_chunks_open("/api/event", vec![shown])
                    .defer_sse(breaks.clone(), broken),
                Script::sse_chunks_open("/api/event", vec![connected()])
                    .defer_sse(replaced.clone(), own_turn()),
                // Whether the prompt still waits, then the turn before it.
                running(Some(WAKE)),
                history(rows.clone()),
            ]);
        } else {
            after.push(
                Script::sse_chunks_open("/api/event", vec![shown + &admitted(12)])
                    .defer_sse(replaced.clone(), own_turn()),
            );
        }
        after.extend([
            history(rows),
            running(Some(WAKE)),
            pending(&[]).signal_response(replaced),
            history(taken.clone()),
            history(taken.clone()),
            finished(),
        ]);
        let settled = Arc::new(Notify::new());
        if own_breaks {
            // What the replaced stream may have missed is looked for at once.
            after.extend([history(taken), idle().signal_response(settled.clone())]);
        }
        let mut acp = start(&root, after).await?;
        assert_eq!(texts(&[frame(&mut acp).await?]), ["working"]);
        write_rpc(&mut acp.input, hello()).await?;
        tokio::time::sleep(SETTLED).await;
        breaks.notify_one();
        let seen = frames(&mut acp, 3.into()).await?;
        assert_eq!(texts(&seen), [" still", "hello back"], "{seen:?}");
        let reply = seen.last().ok_or("no reply")?;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        if own_breaks {
            answered(&settled).await?;
        }
        close(acp).await?;
    }
    Ok(())
}

/// A client that reads slowly is still being sent the turn's text when a
/// prompt borrows the window and cuts the wait for it off. The text was sent
/// all the same, so history owes only what comes after it.
#[tokio::test]
async fn text_a_slow_client_has_yet_to_read_is_not_sent_again() -> TestResult {
    let root = Scratch::new("acp-woken-slow")?;
    let (prompted, placed) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let rows = json!([answer("msg_1", "working still"), synthetic(WAKE)]);
    let taken = json!([{"type":"user","id":"msg_inp_1"},
        answer("msg_1", "working still"), synthetic(WAKE)]);
    let after = vec![
        window(promoted(1, WAKE) + &text(3, "msg_1", "working")).defer_sse(
            prompted.clone(),
            text(10, "msg_1", " still") + &admitted(12),
        ),
        kind(WAKE, "synthetic"),
        history(json!([])),
        Script::sse_chunks_open("/api/event", vec![connected() + &admitted(12)])
            .defer_sse(placed.clone(), own_turn()),
        Script::json("POST", PROMPT, 200, ADMITTED).signal_response(prompted),
        history(rows),
        running(Some(WAKE)),
        pending(&[]).signal_response(placed),
        history(taken.clone()),
        history(taken),
        finished(),
    ];
    let mut acp = start_buffered(&root, after, 64).await?;
    tokio::time::sleep(SETTLED).await;
    write_rpc(&mut acp.input, hello()).await?;
    // Longer than a borrowed window may take to yield.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let seen = frames(&mut acp, 3.into()).await?;
    assert_eq!(
        texts(&seen),
        ["working", " still", "hello back"],
        "{seen:?}"
    );
    close(acp).await
}

/// An earlier turn's approval is still to be read from the stream when the
/// turn that runs now is followed. The service confirms that this turn runs,
/// but the approval is not its own: it is not asked, and the turn goes on.
#[tokio::test]
async fn an_earlier_turns_approval_is_not_asked_for_the_one_that_runs() -> TestResult {
    let root = Scratch::new("acp-woken-earlier")?;
    let events = promoted(1, WAKE)
        + &text(3, "msg_1", "working")
        + &asking(5, "msg_0", "msg_shell_wake_0")
        + &text(7, "msg_2", "goes on");
    let after = vec![
        window(events),
        kind(WAKE, "synthetic"),
        history(json!([])),
        history(json!([
            answer("msg_1", "working"),
            synthetic(WAKE),
            answer("msg_0", "earlier"),
            synthetic("msg_shell_wake_0"),
        ])),
        running(Some(WAKE)),
    ];
    let mut acp = start(&root, after).await?;
    let mut seen = Vec::new();
    while !texts(&seen).contains(&"goes on") {
        seen.push(frame(&mut acp).await?);
    }
    seen.extend(so_far(&mut acp).await?);
    let asked = |f: &&Value| f["method"] == "session/request_permission";
    assert_eq!(seen.iter().filter(asked).count(), 0, "{seen:?}");
    close(acp).await
}

/// A wake that follows a result's record into the turn that record opened
/// joins it, before the run says that it started or after: a cancel names the
/// record, and an approval for the wake's part of the turn is asked.
#[tokio::test]
async fn a_wake_never_takes_the_turn_a_record_opened() -> TestResult {
    for early in [true, false] {
        let root = Scratch::new("acp-woken-record-first")?;
        let started = event(
            "session.execution.started",
            3,
            json!({"executionID":"exe_1"}),
        );
        let opened = if early {
            read(1, RECORD) + &read(2, WAKE) + &started
        } else {
            read(1, RECORD) + &started + &read(4, WAKE)
        };
        let stopped = Arc::new(Notify::new());
        let after = vec![
            window(opened + &text(5, "msg_1", "working") + &asking(7, "msg_1", WAKE)),
            kind(RECORD, "synthetic"),
            kind(WAKE, "synthetic"),
            history(json!([])),
            Script::status("POST", "/api/session/ses_1/interrupt", 204)
                .expect_json(json!({"resumePending":true,"inputID":RECORD}))
                .signal_response(stopped.clone()),
        ];
        let mut acp = start(&root, after).await?;
        let seen = frames(&mut acp, "session/request_permission".into()).await?;
        assert_eq!(texts(&seen), ["working"], "{seen:?}");
        cancel(&mut acp).await?;
        answered(&stopped).await?;
        close(acp).await?;
    }
    Ok(())
}

/// The turn ends while the window is gone, and a result's record opens the
/// next one, which has written something by the time the window is back. That
/// is the next turn's to show, whether it still runs or has ended by then:
/// nothing is shown twice, also when its own events are read afterwards.
#[tokio::test]
async fn an_ended_turn_is_not_shown_with_the_output_of_the_next() -> TestResult {
    for runs in [true, false] {
        let root = Scratch::new("acp-woken-successor")?;
        let rows = json!([
            answer("msg_2", "next"),
            synthetic(RECORD),
            answer("msg_1", "working, done"),
            synthetic(WAKE),
        ]);
        let placed = Arc::new(Notify::new());
        let settled = Arc::new(Notify::new());
        let late = promoted(6, RECORD) + &text(8, "msg_2", "next") + &succeeded(10);
        let mut after = vec![
            ending_window(promoted(1, WAKE) + &text(3, "msg_1", "working")),
            kind(WAKE, "synthetic"),
            history(json!([])),
            window(String::new()).defer_sse(placed.clone(), late),
            history(rows.clone()),
        ];
        if runs {
            after.extend([
                running(Some(RECORD)),
                history(rows.clone()),
                history(json!([])),
                pending(&[]).signal_response(placed),
                // It ends, and what it is owed is read.
                history(rows.clone()),
                idle(),
                history(rows).signal_response(settled.clone()),
            ]);
        } else {
            after.extend([idle(), history(rows).signal_response(placed.clone())]);
        }
        let mut acp = start(&root, after).await?;
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(frame(&mut acp).await?);
        }
        assert_eq!(texts(&seen), ["working", ", done", "next"], "{seen:?}");
        if runs {
            answered(&settled).await?;
        } else {
            tokio::time::sleep(SETTLED).await;
        }
        cancel(&mut acp).await?;
        assert_eq!(so_far(&mut acp).await?, Vec::<Value>::new());
        close(acp).await?;
    }
    Ok(())
}

/// While the window is gone a result's record joins the followed turn, which
/// then ends, and another client's prompt follows. That prompt hides the
/// record from the first look at history, but the record is still this turn's:
/// all of the turn is shown. In the second case a wake came after the prompt,
/// and a record that opens yet another turn arrives during recovery: that
/// turn's text is left for its own events to show.
#[tokio::test]
async fn a_later_prompt_does_not_hide_the_end_of_the_turn_before_it() -> TestResult {
    let (wake, record) = ("msg_question_wake_2", "msg_shell_result_2");
    for successor in [false, true] {
        let root = Scratch::new("acp-woken-hidden")?;
        let mut rows = vec![
            json!({"type":"user","id":"msg_other"}),
            answer("msg_2", "final"),
            synthetic(RECORD),
            answer("msg_1", "working, done"),
            synthetic(WAKE),
        ];
        let (placed, settled) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let late = promoted(20, record) + &text(22, "msg_4", "next") + &succeeded(24);
        let mut after = vec![
            ending_window(promoted(1, WAKE) + &text(3, "msg_1", "working")),
            kind(WAKE, "synthetic"),
            history(json!([])),
            window(String::new()).defer_sse(placed.clone(), late),
        ];
        let mut expected = vec!["working", ", done", "final"];
        if successor {
            rows.splice(0..0, [answer("msg_3", "later"), synthetic(wake)]);
            after.extend([history(json!(rows)), idle()]);
            rows.splice(0..0, [answer("msg_4", "ne"), synthetic(record)]);
            after.extend([
                history(json!(rows)),
                history(json!(rows)).signal_response(placed),
                kind(record, "synthetic"),
                history(json!([])).signal_response(settled.clone()),
            ]);
            expected.extend(["later", "next"]);
        } else {
            after.extend([
                history(json!(rows)),
                running(None),
                history(json!(rows)).signal_response(settled.clone()),
            ]);
        }
        let mut acp = start(&root, after).await?;
        let mut seen = Vec::new();
        for _ in &expected {
            seen.push(frame(&mut acp).await?);
        }
        assert_eq!(texts(&seen), expected, "{seen:?}");
        answered(&settled).await?;
        assert_eq!(so_far(&mut acp).await?, Vec::<Value>::new());
        close(acp).await?;
    }
    Ok(())
}

/// Two turns nobody saw are shown from history, and only then do their own
/// events arrive. Neither is opened again, the earlier one no more than the
/// last: nothing is shown twice, and a cancel has nothing to stop.
#[tokio::test]
async fn late_events_of_recovered_turns_open_none_of_them_again() -> TestResult {
    let root = Scratch::new("acp-woken-late")?;
    let (second, third) = ("msg_question_wake_2", "msg_agent_result_wake_3");
    let rows = json!([
        answer("msg_3", "third"),
        synthetic(third),
        answer("msg_2", "second"),
        synthetic(second),
        answer("msg_1", "first"),
        synthetic(WAKE),
    ]);
    let late = promoted(6, second)
        + &text(8, "msg_2", "second")
        + &succeeded(10)
        + &promoted(11, third)
        + &text(13, "msg_3", "third")
        + &succeeded(15);
    let placed = Arc::new(Notify::new());
    let after = vec![
        ending_window(promoted(1, WAKE) + &text(3, "msg_1", "first") + &succeeded(5)),
        kind(WAKE, "synthetic"),
        history(json!([])),
        window(String::new()).defer_sse(placed.clone(), late),
        history(rows.clone()),
        idle(),
        history(rows.clone()),
        history(rows).signal_response(placed),
    ];
    let mut acp = start(&root, after).await?;
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(frame(&mut acp).await?);
    }
    assert_eq!(texts(&seen), ["first", "second", "third"], "{seen:?}");
    tokio::time::sleep(SETTLED).await;
    cancel(&mut acp).await?;
    assert_eq!(so_far(&mut acp).await?, Vec::<Value>::new());
    close(acp).await
}

/// A prompt waits behind a turn whose events were lost, and the service
/// cannot say at first what runs. Nothing more comes on either stream, as the
/// turn waits for an approval: it is looked for again until it can be asked.
#[tokio::test]
async fn a_queued_prompt_looks_again_for_the_turn_it_waits_behind() -> TestResult {
    let root = Scratch::new("acp-woken-behind")?;
    let (prompted, approved) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let broken = "event: message\r\ndata: {broken\r\n\r\n".to_owned();
    let rows = json!([answer("msg_1", "working"), synthetic(WAKE)]);
    let taken = json!([{"type":"user","id":"msg_inp_1"},
        answer("msg_1", "working"), synthetic(WAKE)]);
    let unread = || {
        let refused = r#"{"error":"unreadable"}"#;
        Script::json("GET", "/api/session/active", 400, refused)
    };
    let after = vec![
        window(promoted(1, WAKE) + &text(3, "msg_1", "working"))
            .defer_sse(prompted.clone(), broken),
        kind(WAKE, "synthetic"),
        history(json!([])),
        Script::sse_chunks_open("/api/event", vec![connected() + &admitted(12)])
            .defer_sse(approved.clone(), own_turn()),
        Script::json("POST", PROMPT, 200, ADMITTED).signal_response(prompted),
        history(rows.clone()),
        unread(),
        history(rows.clone()),
        unread(),
        history(rows),
        running(Some(WAKE)),
        pending(&[("per_1", Some(WAKE))]),
        running(Some(WAKE)),
        replied("per_1").signal_response(approved),
        history(taken.clone()),
        history(taken),
        finished(),
    ];
    let mut acp = start(&root, after).await?;
    assert_eq!(texts(&[frame(&mut acp).await?]), ["working"]);
    write_rpc(&mut acp.input, hello()).await?;
    let ask = frame(&mut acp).await?;
    assert_eq!(ask["method"], "session/request_permission", "{ask}");
    allow(&mut acp, &ask).await?;
    let seen = frames(&mut acp, 3.into()).await?;
    assert_eq!(texts(&seen), ["hello back"], "{seen:?}");
    close(acp).await
}

/// The prompt's stream is replaced after its own turn already ran, behind a
/// background turn that was being followed. The prompt has its outcome at
/// once, and the turn before it is left as well: shown to its end, and no
/// longer what a cancel stops.
#[tokio::test]
async fn a_prompt_found_finished_leaves_the_turn_before_it() -> TestResult {
    let root = Scratch::new("acp-woken-left")?;
    let (prompted, breaks) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let settled = Arc::new(Notify::new());
    let broken = "event: message\r\ndata: {broken\r\n\r\n".to_owned();
    let mut reply = answer("msg_3", "hello back");
    reply["finish"] = "stop".into();
    let rows = json!([reply, {"type":"user","id":"msg_inp_1"},
        answer("msg_1", "working, done"), synthetic(WAKE)]);
    let after = vec![
        window(promoted(1, WAKE) + &text(3, "msg_1", "working"))
            .defer_sse(prompted.clone(), broken.clone()),
        kind(WAKE, "synthetic"),
        history(json!([])),
        Script::json("POST", PROMPT, 200, ADMITTED).signal_response(prompted),
        Script::sse_chunks_open("/api/event", vec![connected()]).defer_sse(breaks.clone(), broken),
        Script::sse_chunks_open("/api/event", vec![connected()]),
        idle(),
        // The prompt's answer, then the end of the turn before it.
        history(rows.clone()),
        history(rows.clone()),
        history(rows.clone()),
        // What the replaced stream may have missed.
        history(rows),
        idle().signal_response(settled.clone()),
    ];
    let mut acp = start(&root, after).await?;
    assert_eq!(texts(&[frame(&mut acp).await?]), ["working"]);
    write_rpc(&mut acp.input, hello()).await?;
    tokio::time::sleep(SETTLED).await;
    breaks.notify_one();
    let seen = frames(&mut acp, 3.into()).await?;
    let mut shown = texts(&seen);
    shown.sort_unstable();
    assert_eq!(shown, [", done", "hello back"], "{seen:?}");
    cancel(&mut acp).await?;
    answered(&settled).await?;
    assert_eq!(so_far(&mut acp).await?, Vec::<Value>::new());
    close(acp).await
}
