//! What a client that asked is told of a background turn or work whose end was
//! cut off: by a lost window, a history that cannot be read, or a slow client.
use super::acp_background::*;
use super::acp_close::{start_as, Acp, WINDOW};
use super::acp_woken::*;
use super::event_stream::connected;
use super::*;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

/// The wake that joins the turn [`RECORD`] opened.
const JOINED: &str = "msg_shell_wake_op_1";
const CHILD: &str = "/api/session/ses_c1/message?order=desc&limit=50";
/// Long enough for all that was sent to be taken in.
const SETTLED: Duration = Duration::from_millis(200);
const UNREADABLE: &str = r#"{"error":"unreadable"}"#;

/// A window that the service ends right after `events`.
fn ending(events: &str) -> Script {
    Script::sse("GET", &WINDOW[4..], &(connected() + events))
}

fn active(sessions: Value) -> Script {
    let body = json!({ "data": sessions }).to_string();
    Script::json("GET", "/api/session/active", 200, &body)
}

fn idle() -> Script {
    active(json!({}))
}

fn synthetic(input: &str) -> Value {
    json!({"type":"synthetic","id":input})
}

fn answer(message: &str, finish: &str, text: &str) -> Value {
    json!({"type":"assistant","id":message,"finish":finish,
        "content":[{"type":"text","text":text}]})
}

fn child(rows: Value) -> Script {
    Script::json("GET", CHILD, 200, &json!({ "data": rows }).to_string())
}

fn no_child() -> Script {
    Script::json("GET", CHILD, 400, UNREADABLE)
}

fn read(seq: u64, input: &str) -> String {
    event("session.input.promoted", seq, json!({ "inputID": input }))
}

/// Everything told until `count` texts and notifications of Grapt's own were,
/// and once more has settled.
async fn told_of(acp: &mut Acp, count: usize) -> TestResult<Vec<Value>> {
    let mut seen = Vec::new();
    while story(&seen).len() < count {
        seen.push(frame(acp).await?);
    }
    seen.extend(settled(acp).await?);
    Ok(story(&seen))
}

/// A turn read its record and its wake, and ended with the window gone. Its
/// own close says so, once, also if it still ran when the window was back, and
/// also if an earlier turn had come before.
#[tokio::test]
async fn a_turn_whose_wake_was_read_before_the_gap_is_over_once() -> TestResult {
    let rows = |text: &str| {
        history(json!([
            answer("msg_2", "stop", text),
            synthetic(JOINED),
            synthetic(RECORD),
            answer("msg_1", "stop", "one"),
            synthetic(WAKE),
        ]))
    };
    for (earlier, still) in [(false, false), (true, false), (false, true), (true, true)] {
        let root = Scratch::new("acp-background-read")?;
        let (mut events, mut after) = (String::new(), Vec::new());
        let mut expected = Vec::new();
        if earlier {
            events = promoted(1, WAKE) + &text(3, "msg_1", "one") + &succeeded(5);
            after = vec![kind(WAKE, "synthetic"), history(json!([]))];
            expected = vec![json!("one"), turn(WAKE, "end_turn")];
        }
        events += &(read(6, RECORD) + &read(7, JOINED));
        events += &event("session.execution.started", 8, json!({"executionID":"exe"}));
        events += &text(9, "msg_2", "two");
        after.extend([
            ending(&events),
            kind(RECORD, "synthetic"),
            kind(JOINED, "synthetic"),
            // The record's admission was not seen: this says what ended.
            kind(RECORD, "synthetic"),
            history(json!([])),
        ]);
        let ended = Arc::new(Notify::new());
        if still {
            after.extend([
                window(String::new()).defer_sse(ended.clone(), succeeded(20)),
                rows("two"),
                running(Some(RECORD)),
                Script::json(
                    "GET",
                    "/api/session/ses_1/permission",
                    200,
                    r#"{"data":[]}"#,
                )
                .signal_response(ended),
            ]);
        } else {
            after.push(window(String::new()));
        }
        after.extend([rows("two"), idle()]);
        // What is owed of the record's part and the wake's, and how it ended.
        after.extend([rows("two"), rows("two"), rows("two")]);
        expected.extend([json!("two"), turn(RECORD, "end_turn")]);
        let mut acp = told(&root, after).await?;
        let seen = told_of(&mut acp, expected.len()).await?;
        assert_eq!(seen, expected, "earlier: {earlier}, still: {still}");
        close(acp).await?;
    }
    Ok(())
}

/// The first turn a freshly attached Session is seen to run starts on a record,
/// and the window is lost before its wake. History has the rest: the turn is
/// over once, by its opener, however it is that history gets read.
#[tokio::test]
async fn the_first_turn_of_a_session_may_be_split_by_a_gap() -> TestResult {
    let root = Scratch::new("acp-background-first")?;
    let rows = json!([
        answer("msg_2", "stop", "two"),
        synthetic(JOINED),
        {"type":"synthetic","id":RECORD,"metadata":shell_end("op_1")},
        {"type":"user","id":"msg_other"},
    ]);
    let started = event("session.execution.started", 2, json!({"executionID":"exe"}));
    let after = vec![
        ending(&(read(1, RECORD) + &started)),
        Script::json(
            "GET",
            format!("/api/session/ses_1/message/{RECORD}"),
            200,
            &json!({"data":{"type":"synthetic","id":RECORD,"metadata":shell_end("op_1")}})
                .to_string(),
        ),
        kind(RECORD, "synthetic"),
        history(json!([])),
        window(String::new()),
        history(rows.clone()),
        idle(),
        history(rows.clone()),
        history(rows),
    ];
    let mut acp = told(&root, after).await?;
    let expected = [command("op_1"), json!("two"), turn(RECORD, "end_turn")];
    assert_eq!(told_of(&mut acp, 3).await?, expected);
    close(acp).await
}

/// The same turn, with a prompt of the client's sent while the service cannot
/// say what runs: the prompt's own look at history shows all of the turn, and
/// only then is it over.
#[tokio::test]
async fn a_prompt_after_the_gap_ends_a_split_turn_as_history_does() -> TestResult {
    let root = Scratch::new("acp-background-split-prompt")?;
    let rows = json!([
        {"type":"user","id":"msg_inp_1"},
        answer("msg_2", "stop", "two"),
        synthetic(JOINED),
        synthetic(RECORD),
        {"type":"user","id":"msg_other"},
    ]);
    let started = event("session.execution.started", 2, json!({"executionID":"exe"}));
    let first = admits(0, RECORD, "synthetic", shell_end("op_1")) + &read(1, RECORD) + &started;
    let own = promoted(12, "msg_inp_1") + &text(14, "msg_3", "hello back") + &succeeded(16);
    let (failed, prompted) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let unsaid = || Script::json("GET", "/api/session/active", 400, UNREADABLE);
    let mut after = vec![
        ending(&first),
        kind(RECORD, "synthetic"),
        history(json!([])),
        window(String::new()).defer_sse(prompted.clone(), admitted(11)),
        unsaid().signal_response(failed.clone()),
        Script::sse_chunks_open("/api/event", vec![connected() + &admitted(11) + &own]),
        Script::json("POST", PROMPT, 200, ADMITTED).signal_response(prompted),
        finished(),
    ];
    // It is asked again meanwhile, as often as there is time for.
    after.extend((0..10).map(|_| unsaid().optional()));
    after.extend((0..20).map(|_| history(rows.clone()).optional()));
    let mut acp = told(&root, after).await?;
    failed.notified().await;
    write_rpc(&mut acp.input, hello()).await?;
    let seen = frames(&mut acp, 3.into()).await?;
    let expected = [
        command("op_1"),
        json!("two"),
        turn(RECORD, "end_turn"),
        json!("hello back"),
    ];
    assert_eq!(story(&seen), expected);
    close(acp).await
}

/// What is told of a helper that was running when the window was lost. `looks`
/// are what the service then says of it, one at a time, and `rows` its history,
/// if that is read; its Session then goes on as `late`.
async fn helper_past_a_gap(
    looks: Vec<Script>,
    rows: Option<Value>,
    late: String,
) -> TestResult<Value> {
    let root = Scratch::new("acp-background-run")?;
    let looked = Arc::new(Notify::new());
    let opened = promoted(1, WAKE)
        + &spawns(3, "call_1", "ses_c1", "sub_1")
        + &text(5, "msg_1", "working")
        + &succeeded(7);
    let mut after = vec![
        ending(&opened),
        kind(WAKE, "synthetic"),
        history(json!([])),
        window(String::new()).defer_sse(looked.clone(), late),
        history(json!([synthetic(WAKE)])),
    ];
    let mut looks = looks.into_iter();
    after.extend(looks.next());
    // What the followed Session itself runs.
    after.push(idle());
    after.extend(looks);
    if let Some(last) = after.pop() {
        after.push(last.signal_response(looked));
    }
    after.extend(rows.map(child));
    let mut acp = told(&root, after).await?;
    let mut seen = told_of(&mut acp, 3).await?;
    close(acp).await?;
    assert_eq!(seen[..2], [json!("working"), turn(WAKE, "end_turn")]);
    Ok(seen.split_off(2).into())
}

fn running_as(run: Option<&str>) -> Script {
    let mut row = json!({"type":"running"});
    if let Some(run) = run {
        row["executionID"] = run.into();
    }
    active(json!({ "ses_c1": row }))
}

/// An answer that cannot be understood, one that names no Session or run by a
/// valid id included, does not say that nothing runs: the helper, in the middle
/// of a step, is asked for again and followed to its end.
#[tokio::test]
async fn a_malformed_answer_does_not_stop_a_running_helper() -> TestResult {
    let malformed = [
        r#"{}"#,
        r#"{"data":[]}"#,
        r#"{"data":{"ses_c1":{}}}"#,
        r#"{"data":{"ses_c1":{"type":"running","executionID":7}}}"#,
        r#"{"data":{"ses_c1":{"type":"running","executionID":""}}}"#,
        r#"{"data":{"":{"type":"running"}}}"#,
        r#"{"data":{"ses_":{"type":"running"}}}"#,
        r#"{"data":{"msg_c1":{"type":"running","executionID":"exe_ses_c1"}}}"#,
    ];
    for bodies in malformed.chunks(4) {
        let refused = |body: &&str| Script::json("GET", "/api/session/active", 200, body);
        let mut looks: Vec<Script> = bodies.iter().map(refused).collect();
        looks.push(running_as(Some(&run_of("ses_c1"))));
        let done = elsewhere("session.execution.succeeded", 9, "ses_c1", json!({}));
        let seen = helper_past_a_gap(looks, None, done).await?;
        assert_eq!(seen, json!([helper("sub_1", "completed")]), "{bodies:?}");
    }
    Ok(())
}

/// A run of the helper's fails, which `run` names if it says.
fn fails(run: Option<&str>) -> String {
    let mut data = json!({"error":{"type":"provider.error","message":"no"}});
    if let Some(run) = run {
        data["executionID"] = run.into();
    }
    elsewhere("session.execution.failed", 9, "ses_c1", data)
}

fn broken(id: &str) -> Value {
    let error = json!({"type":"provider.error","message":"no"});
    json!({"type":"assistant","id":id,"error":error,"content":[]})
}

/// What a helper that was given more to do runs on next.
fn more() -> Value {
    json!({"type":"synthetic","id":"msg_more",
        "metadata":{"source":"agent-followup","messageID":"msg_f"}})
}

/// The helper did what it was started for, and then failed at more.
fn failed_later() -> Script {
    let done = answer("msg_c", "stop", "report");
    child(json!([broken("msg_d"), more(), done, task("ses_c1")]))
}

/// A started prompt loses its stream, and with it the end of a helper's own
/// run. The new stream tells at once that a later run of the helper's failed:
/// that is not how its own ended, whether the service knows of the later run or
/// cannot say what runs. One still in its own run is followed to its end.
/// A client that did not ask has the service asked nothing more.
#[tokio::test]
async fn a_prompts_lost_stream_never_lends_a_helper_a_later_end() -> TestResult {
    let (own, later) = (run_of("ses_c1"), "exe_later");
    let asked = json!({"_meta":{"grapt/backgroundEvents":true}});
    let unsaid = || Script::json("GET", "/api/session/active", 400, UNREADABLE);
    let rows = || {
        let reply = answer("msg_3", "stop", "hello back");
        history(json!([reply, {"type":"user","id":"msg_inp_1"}]))
    };
    let completed = Some("completed");
    for (told, look, end, status) in [
        (
            true,
            vec![running_as(Some(later)), failed_later()],
            Some(later),
            completed,
        ),
        (true, vec![idle(), failed_later()], Some(later), completed),
        // Unanswered, it is looked for in history as well.
        (
            true,
            vec![unsaid(), rows(), failed_later()],
            Some(later),
            completed,
        ),
        (
            true,
            vec![unsaid(), rows(), failed_later()],
            None,
            completed,
        ),
        (
            true,
            vec![running_as(None), failed_later()],
            Some(later),
            completed,
        ),
        (
            true,
            vec![running_as(Some(&own))],
            Some(own.as_str()),
            Some("failed"),
        ),
        (false, Vec::new(), Some(later), None),
    ] {
        let root = Scratch::new("acp-background-rebind")?;
        let lost = connected()
            + &admitted(1)
            + &promoted(2, "msg_inp_1")
            + &spawns(4, "call_1", "ses_c1", "sub_1")
            + &text(6, "msg_3", "hello");
        let mut after = vec![
            window(String::new()),
            Script::sse("GET", "/api/event", &lost),
            Script::json("POST", PROMPT, 200, ADMITTED),
            history(json!([])),
            Script::sse_chunks_open(
                "/api/event",
                vec![connected() + &fails(end) + &succeeded(9)],
            ),
            Script::json(
                "GET",
                "/api/session/ses_1/permission",
                200,
                r#"{"data":[]}"#,
            ),
            running(None),
            rows(),
        ];
        after.extend(look);
        after.extend([rows(), finished()]);
        let capabilities = if told { asked.clone() } else { json!({}) };
        let mut acp = start_as(&root, after, 65_536, capabilities).await?;
        write_rpc(&mut acp.input, hello()).await?;
        let seen = frames(&mut acp, 3.into()).await?;
        let reply = seen.last().ok_or("no reply")?;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        let mut expected = vec![json!("hello")];
        expected.extend(status.map(|status| helper("sub_1", status)));
        expected.push(json!(" back"));
        assert_eq!(story(&seen), expected, "{end:?}");
    }
    Ok(())
}

/// With nothing known to be lost, an end that names another run than the
/// helper's own is still not taken for it: its history says how that ended.
#[tokio::test]
async fn an_end_that_names_another_run_is_not_the_helpers_own() -> TestResult {
    let root = Scratch::new("acp-background-other-run")?;
    let opened = promoted(1, WAKE)
        + &spawns(3, "call_1", "ses_c1", "sub_1")
        + &fails(Some("exe_later"))
        + &text(5, "msg_1", "working");
    let after = vec![
        window(opened),
        kind(WAKE, "synthetic"),
        history(json!([])),
        failed_later(),
    ];
    let mut acp = told(&root, after).await?;
    let expected = [helper("sub_1", "completed"), json!("working")];
    assert_eq!(told_of(&mut acp, 2).await?, expected);
    close(acp).await
}

/// A helper's Session is given an input of the service's own, and runs on it.
fn resumed(input: &str, metadata: Value) -> String {
    let body = json!({"type":"synthetic","delivery":"steer",
        "data":{"text":"x","metadata":metadata}});
    let data = json!({"inputID":input,"input":body});
    elsewhere("session.input.admitted", 103, "ses_c1", data) + &begins("ses_c1", "exe_later")
}

/// Runs of the helper's end before the result of the call that started it is
/// read, with its stream lost in between or not. One that names another run than
/// its own is not taken for it, nor one without a name once its own may have
/// been missed: its history says how that ended.
#[tokio::test]
async fn an_end_read_before_its_call_is_the_helpers_only_by_its_own_run() -> TestResult {
    let (own, later) = (run_of("ses_c1"), Some("exe_later"));
    let began = || given("ses_c1") + &begins("ses_c1", &own);
    let did = |run: &str| {
        let data = json!({ "executionID": run });
        elsewhere("session.execution.succeeded", 8, "ses_c1", data)
    };
    let rows = || {
        let reply = answer("msg_3", "stop", "hello back");
        history(json!([reply, {"type":"user","id":"msg_inp_1"}]))
    };
    let more = || resumed("msg_more", more()["metadata"].clone());
    let woken = || resumed("msg_shell_wake_9", json!({"kind":"shell_result"}));
    for (before, lost, read, status) in [
        (began() + &fails(later), None, true, "completed"),
        (
            began() + &did(&own) + &fails(later),
            None,
            false,
            "completed",
        ),
        (began() + &fails(Some(&own)), None, false, "failed"),
        (began() + &fails(None), None, false, "failed"),
        (
            began() + &fails(later),
            Some(String::new()),
            true,
            "completed",
        ),
        (began(), Some(fails(later)), true, "completed"),
        (
            began() + &fails(Some(&own)),
            Some(String::new()),
            false,
            "failed",
        ),
        (
            began() + &fails(None),
            Some(String::new()),
            true,
            "completed",
        ),
        // What began unseen is no run of its own.
        (
            given("ses_c1"),
            Some(begins("ses_c1", "exe_later") + &fails(later)),
            true,
            "completed",
        ),
        // Nor can one be told whose beginning was all missed.
        (String::new(), Some(fails(later)), false, "finished"),
        // Nor does what it runs on later say how it began.
        (more() + &fails(later), None, false, "finished"),
        (woken() + &fails(later), None, false, "finished"),
        (
            String::new(),
            Some(more() + &fails(later)),
            false,
            "finished",
        ),
        (
            more() + &began() + &fails(Some(&own)),
            None,
            false,
            "failed",
        ),
    ] {
        let root = Scratch::new("acp-background-early-end")?;
        let case = format!("{before} lost: {lost:?}");
        let opened = connected() + &admitted(1) + &promoted(2, "msg_inp_1") + &before;
        let called = spawned(4, "call_1", "ses_c1", "sub_1");
        let ends = called + &text(6, "msg_3", "hello back") + &succeeded(8);
        let mut after = vec![
            window(String::new()),
            Script::json("POST", PROMPT, 200, ADMITTED),
            history(json!([])),
        ];
        if let Some(late) = lost {
            let permission = "/api/session/ses_1/permission";
            after.extend([
                Script::sse("GET", "/api/event", &opened),
                Script::sse_chunks_open("/api/event", vec![connected() + &late + &ends]),
                Script::json("GET", permission, 200, r#"{"data":[]}"#),
                running(None),
                rows(),
                rows(),
            ]);
        } else {
            after.push(Script::sse_chunks_open("/api/event", vec![opened + &ends]));
        }
        after.extend(read.then(failed_later));
        after.push(finished());
        let mut acp = told(&root, after).await?;
        write_rpc(&mut acp.input, hello()).await?;
        let seen = frames(&mut acp, 3.into()).await?;
        let expected = [helper("sub_1", status), json!("hello back")];
        assert_eq!(story(&seen), expected, "{case}");
    }
    Ok(())
}

/// A helper's run ends with the window gone, and the result of the call that
/// started it is read once that is back. No event tells of the end any more, nor
/// is anything else lost that would have the service asked: it is, all the same.
#[tokio::test]
async fn an_end_lost_before_its_call_is_read_is_looked_for() -> TestResult {
    let root = Scratch::new("acp-background-lost-end")?;
    let began = given("ses_c1") + &begins("ses_c1", &run_of("ses_c1"));
    let opened = promoted(1, WAKE) + &text(3, "msg_1", "working") + &began;
    let late = spawned(5, "call_1", "ses_c1", "sub_1") + &succeeded(7);
    let placed = Arc::new(Notify::new());
    let pending = "/api/session/ses_1/permission";
    let rows = || history(json!([answer("msg_1", "stop", "working"), synthetic(WAKE)]));
    let after = vec![
        ending(&opened),
        kind(WAKE, "synthetic"),
        history(json!([])),
        window(String::new()).defer_sse(placed.clone(), late),
        rows(),
        running(Some(WAKE)),
        Script::json("GET", pending, 200, r#"{"data":[]}"#).signal_response(placed),
        // The turn is over, what it is owed and how it ended.
        rows(),
        idle(),
        rows(),
        rows(),
        // The helper is asked for.
        idle(),
        child(json!([answer("msg_c", "stop", "report"), task("ses_c1")])),
    ];
    let mut acp = told(&root, after).await?;
    let expected = [
        json!("working"),
        turn(WAKE, "end_turn"),
        helper("sub_1", "completed"),
    ];
    assert_eq!(told_of(&mut acp, 3).await?, expected);
    close(acp).await
}

/// The helper was given more to do while the window was gone. Only the run it
/// was started for says how that ended: what came of the later one is never
/// taken for it, and where the two cannot be told apart neither is.
#[tokio::test]
async fn a_later_run_of_a_helper_says_nothing_of_its_first() -> TestResult {
    let stopped = |id: &str| answer(id, "tool-calls", "looking");
    let failed = broken;
    let done = |id: &str| answer(id, "stop", "report");
    let more = more();
    let other = synthetic("msg_other");
    let woken = synthetic("msg_shell_wake_9");
    let asked = json!({"type":"user","id":"msg_asked"});
    let (own, later) = (run_of("ses_c1"), "exe_later");
    // A stream that goes on with nothing said of the helper.
    let quiet = || event("session.status", 90, json!({"status":{"type":"idle"}}));
    // Both are over.
    for (last, next, first, status) in [
        (failed("msg_d"), &more, done("msg_c"), "completed"),
        (stopped("msg_d"), &more, done("msg_c"), "completed"),
        (failed("msg_d"), &woken, done("msg_c"), "completed"),
        (done("msg_d"), &more, failed("msg_c"), "failed"),
        (done("msg_d"), &more, stopped("msg_c"), "cancelled"),
        // What another input opened, or joined, is not told apart.
        (failed("msg_d"), &other, done("msg_c"), "finished"),
        (stopped("msg_d"), &asked, done("msg_c"), "finished"),
    ] {
        let rows = json!([last, next, first, task("ses_c1")]);
        let case = format!("{status}: {rows}");
        let seen = helper_past_a_gap(vec![idle()], Some(rows), quiet()).await?;
        assert_eq!(seen, json!([helper("sub_1", status)]), "{case}");
    }
    // The later run goes on, and then fails. Without its name, nobody can say
    // which of them it is that goes on.
    for (runs, fail, last, next, status) in [
        (
            Some(later),
            Some(later),
            stopped("msg_d"),
            &more,
            "completed",
        ),
        (None, None, failed("msg_d"), &more, "completed"),
        (None, Some(later), failed("msg_d"), &other, "finished"),
    ] {
        let rows = json!([last, next, done("msg_c"), task("ses_c1")]);
        let case = format!("{runs:?}, {fail:?}: {rows}");
        let seen = helper_past_a_gap(vec![running_as(runs)], Some(rows), fails(fail)).await?;
        assert_eq!(seen, json!([helper("sub_1", status)]), "{case}");
    }
    // Its own run ends on the stream, known by its name alone.
    let seen = helper_past_a_gap(vec![running_as(None)], None, fails(Some(&own))).await?;
    assert_eq!(seen, json!([helper("sub_1", "failed")]));
    Ok(())
}

/// Two helpers were running when the window was lost. The service is asked
/// once which of them still are. One was stopped within a step: with no wake to
/// come, its unfinished answer says so. The other was still running, but its
/// end was missed as well, so its wake is what tells that it is over.
#[tokio::test]
async fn a_helper_stopped_during_a_gap_is_told_with_and_without_a_wake() -> TestResult {
    for (readable, status) in [(true, "cancelled"), (false, "finished")] {
        let root = Scratch::new("acp-background-helpers")?;
        let woken = "msg_agent_result_wake_sub_1";
        let rows = json!([synthetic(WAKE)]);
        let opened = promoted(1, WAKE)
            + &spawns(3, "call_1", "ses_c1", "sub_1")
            + &spawns(5, "call_2", "ses_c2", "sub_2")
            + &text(7, "msg_1", "working")
            + &succeeded(9);
        let looked = Arc::new(Notify::new());
        let stopped = |child| json!([answer("msg_c", "tool-calls", "looking"), task(child)]);
        let late = admits(20, woken, "synthetic", helper_wake("sub_1"));
        let other = "/api/session/ses_c2/message?order=desc&limit=50";
        let other = Script::json(
            "GET",
            other,
            200,
            &json!({ "data": stopped("ses_c2") }).to_string(),
        );
        let after = vec![
            ending(&opened),
            kind(WAKE, "synthetic"),
            history(json!([])),
            window(String::new()).defer_sse(looked.clone(), late),
            active(json!({"ses_c1":{"type":"running","executionID":run_of("ses_c1")}})),
            other,
            history(rows),
            idle().signal_response(looked),
            if readable {
                child(stopped("ses_c1"))
            } else {
                no_child()
            },
        ];
        let mut acp = told(&root, after).await?;
        let expected = [
            json!("working"),
            turn(WAKE, "end_turn"),
            helper("sub_2", "cancelled"),
            helper("sub_1", status),
        ];
        assert_eq!(told_of(&mut acp, 4).await?, expected);
        close(acp).await?;
    }
    Ok(())
}

/// Neither what runs nor a helper's history can be read at first. The helper is
/// kept, nothing is made up of its end, and it is asked for again on a
/// connection that has nothing more to say.
#[tokio::test]
async fn a_helper_that_cannot_be_read_is_asked_for_again() -> TestResult {
    let root = Scratch::new("acp-background-unread")?;
    let opened = promoted(1, WAKE)
        + &spawns(3, "call_1", "ses_c1", "sub_1")
        + &text(5, "msg_1", "working")
        + &succeeded(7);
    let error = json!({"type":"provider.error","message":"no"});
    let failed =
        json!([{"type":"assistant","id":"msg_c","error":error,"content":[]}, task("ses_c1")]);
    let after = vec![
        ending(&opened),
        kind(WAKE, "synthetic"),
        history(json!([])),
        window(String::new()),
        Script::json("GET", "/api/session/active", 400, UNREADABLE),
        history(json!([synthetic(WAKE)])),
        idle(),
        idle(),
        no_child(),
        idle(),
        child(failed),
    ];
    let mut acp = told(&root, after).await?;
    let expected = [
        json!("working"),
        turn(WAKE, "end_turn"),
        helper("sub_1", "failed"),
    ];
    assert_eq!(told_of(&mut acp, 3).await?, expected);
    close(acp).await
}

/// History is all that tells of a command which ended with the window gone,
/// and the new window stays silent: the client is told without another event.
#[tokio::test]
async fn a_command_found_in_history_is_told_on_a_silent_window() -> TestResult {
    let root = Scratch::new("acp-background-silent")?;
    let rows = json!([
        {"type":"synthetic","id":RECORD,"metadata":shell_end("op_1")},
        answer("msg_1", "stop", "one"),
        synthetic(WAKE),
    ]);
    let after = vec![
        ending(&(promoted(1, WAKE) + &text(3, "msg_1", "one") + &succeeded(5))),
        kind(WAKE, "synthetic"),
        history(json!([])),
        window(String::new()),
        history(rows),
        idle(),
    ];
    let mut acp = told(&root, after).await?;
    let expected = [json!("one"), turn(WAKE, "end_turn"), command("op_1")];
    assert_eq!(told_of(&mut acp, 3).await?, expected);
    close(acp).await
}

fn failure(seq: u64) -> String {
    let error = json!({"error":{"type":"provider.error","message":"no route"}});
    event("session.execution.failed", seq, error)
}

/// What a client is told of a turn that ended with [`failure`].
fn failed(input: &str) -> [Value; 2] {
    let mut over = turn(input, "failed");
    over["params"]["error"] = "no route".into();
    [json!("[system] Execution failed: no route"), over]
}

/// The turn fails while the client takes nothing in, and a prompt then takes
/// its window over before the failure could be sent. It still is, and the
/// notice that the turn is over comes after it.
#[tokio::test]
async fn a_failure_goes_ahead_of_its_notice_past_a_slow_client() -> TestResult {
    let root = Scratch::new("acp-background-slow")?;
    let asked = json!({"_meta":{"grapt/backgroundEvents":true}});
    let own = promoted(12, "msg_inp_1") + &text(14, "msg_3", "hello back") + &succeeded(16);
    let rows = json!([{"type":"user","id":"msg_inp_1"}, synthetic(WAKE)]);
    let ended = Arc::new(Notify::new());
    let after = vec![
        window(promoted(1, WAKE) + &text(3, "msg_1", "working"))
            .defer_sse(ended.clone(), failure(5)),
        kind(WAKE, "synthetic"),
        history(json!([])),
        Script::sse_chunks_open("/api/event", vec![connected() + &admitted(11) + &own]),
        Script::json("POST", PROMPT, 200, ADMITTED),
        history(rows.clone()),
        idle(),
        history(rows),
        finished(),
    ];
    let mut acp = start_as(&root, after, 64, asked).await?;
    let mut seen = vec![frame(&mut acp).await?];
    // One reply nobody reads, and then more diagnostics than there is room for
    // behind it.
    let request = json!({"jsonrpc":"2.0","id":4,"method":"unknown"});
    write_rpc(&mut acp.input, request).await?;
    tokio::time::sleep(SETTLED).await;
    for _ in 0..CliLimits::production().values().acp_inflight * 2 {
        write_rpc(&mut acp.input, json!({"jsonrpc":"2.0","method":"unknown"})).await?;
    }
    tokio::time::sleep(SETTLED).await;
    ended.notify_one();
    tokio::time::sleep(SETTLED).await;
    write_rpc(&mut acp.input, hello()).await?;
    // Longer than a borrowed window may take to yield.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    seen.extend(frames(&mut acp, 3.into()).await?);
    let [update, over] = failed(WAKE);
    let expected = [json!("working"), update, over, json!("hello back")];
    assert_eq!(story(&seen), expected);
    close(acp).await
}

/// The turn fails after a gap, and history cannot be read: first not at all,
/// then not the turn after it. Neither keeps the failure or the notice from the
/// client, nor sets one before the other.
#[tokio::test]
async fn a_failure_goes_ahead_of_its_notice_past_unreadable_history() -> TestResult {
    let root = Scratch::new("acp-background-unplaced")?;
    let unread = || Script::json("GET", HISTORY, 400, UNREADABLE);
    let pending = Script::json(
        "GET",
        "/api/session/ses_1/permission",
        200,
        r#"{"data":[]}"#,
    );
    let placed = Arc::new(Notify::new());
    let before = history(json!([
        {"type":"assistant","id":"msg_1","content":[{"type":"text","text":"working"}]},
        synthetic(WAKE),
    ]));
    let error = json!({"type":"provider.error","message":"no route"});
    let rows = || {
        history(json!([
            answer("msg_2", "stop", "two"),
            synthetic(LATER),
            {"type":"assistant","id":"msg_1","error":error,
                "content":[{"type":"text","text":"working"}]},
            synthetic(WAKE),
        ]))
    };
    let after = vec![
        ending(&(promoted(1, WAKE) + &text(3, "msg_1", "working"))),
        kind(WAKE, "synthetic"),
        history(json!([])),
        window(String::new()).defer_sse(placed.clone(), failure(20)),
        before,
        running(Some(WAKE)),
        pending.signal_response(placed),
        unread(),
        // Placed again: what is owed of the turn, how it ended, the next one.
        rows(),
        idle(),
        rows(),
        rows(),
        unread(),
        rows(),
        idle(),
        rows(),
    ];
    let mut acp = told(&root, after).await?;
    let [update, over] = failed(WAKE);
    let expected = [
        json!("working"),
        update,
        over,
        json!("two"),
        turn(LATER, "end_turn"),
    ];
    assert_eq!(told_of(&mut acp, 5).await?, expected);
    close(acp).await
}
