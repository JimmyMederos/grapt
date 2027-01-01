//! What a client that asked for `grapt/backgroundEvents` is told of turns and
//! work in the background, and that no other client is told anything.
use super::acp::duplex_durable;
use super::acp_close::{start_as, Acp, WINDOW};
use super::acp_woken::*;
use super::event_stream::connected;
use super::*;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

pub(super) const RECORD: &str = "msg_shell_result_op_1";
pub(super) const LATER: &str = "msg_agent_result_wake_sub_9";

/// The three ways to ask, of which only the first is one.
fn asks() -> [(Value, bool); 3] {
    [json!(true), json!("true"), Value::Null].map(|asked| {
        let told = asked == true;
        (json!({"_meta":{"grapt/backgroundEvents":asked}}), told)
    })
}

pub(super) async fn told(root: &Scratch, after: Vec<Script>) -> TestResult<Acp> {
    let asked = json!({"_meta":{"grapt/backgroundEvents":true}});
    start_as(root, after, 65_536, asked).await
}

pub(super) fn admits(seq: u64, input: &str, kind: &str, metadata: Value) -> String {
    let body = json!({"type":kind,"delivery":"steer","data":{"text":"x","metadata":metadata}});
    let data = json!({"inputID":input,"input":body});
    event("session.input.admitted", seq, data)
}

pub(super) fn shell_end(task: &str) -> Value {
    json!({"kind":"shell_record","taskID":task,"status":"exited","exitCode":7,"durationMs":5})
}

pub(super) fn helper_wake(operation: &str) -> Value {
    json!({"kind":"agent_result","subagentOperationID":operation})
}

/// A run of `session`'s, no Session the client has open, ends.
pub(super) fn elsewhere(kind: &str, seq: u64, session: &str, mut data: Value) -> String {
    data["sessionID"] = session.into();
    let id = format!("evt_{session}_{seq}");
    let value = duplex_durable(kind, &id, session, seq, 1, data);
    format!("event: message\r\ndata: {value}\r\n\r\n")
}

/// A call that left `operation` running in the new `child`.
pub(super) fn spawns(seq: u64, call: &str, child: &str, operation: &str) -> String {
    given(child) + &begins(child, &run_of(child)) + &spawned(seq, call, child, operation)
}

/// The new helper's `child` Session is given its [`task`].
pub(super) fn given(child: &str) -> String {
    let input = json!({"type":"user","delivery":"steer","data":{"text":"x"}});
    let admitted = json!({"inputID":task(child)["id"],"input":input});
    elsewhere("session.input.admitted", 101, child, admitted)
}

pub(super) fn begins(child: &str, run: &str) -> String {
    let started = json!({ "executionID": run });
    elsewhere("session.execution.started", 102, child, started)
}

/// The result of the call that started `operation` in `child`.
pub(super) fn spawned(seq: u64, call: &str, child: &str, operation: &str) -> String {
    let result = json!({"agent_id":child,"operation_id":operation});
    called(seq, call, "spawn_agent", &result)
}

/// What a new helper's `child` Session is given to do.
pub(super) fn task(child: &str) -> Value {
    json!({"type":"user","id":format!("msg_task_{child}")})
}

/// The run that [`spawns`] has `child` begin with.
pub(super) fn run_of(child: &str) -> String {
    format!("exe_{child}")
}

fn called(seq: u64, call: &str, tool: &str, result: &Value) -> String {
    let started = json!({"assistantMessageID":"msg_3","callID":call,"name":tool});
    let result = result.to_string();
    let done = json!({"assistantMessageID":"msg_3","callID":call,"executed":true,"metadata":{},
        "content":[{"type":"text","text":result}]});
    event("session.tool.input.started", seq, started)
        + &event("session.tool.success", seq + 1, done)
}

pub(super) fn succeeded(seq: u64) -> String {
    event("session.execution.succeeded", seq, json!({}))
}

pub(super) fn turn(input: &str, stop: &str) -> Value {
    json!({"method":"_grapt/background_turn_ended","params":
        {"sessionId":"ses_1","inputId":input,"stopReason":stop}})
}

pub(super) fn work(kind: &str, id: &str, status: &str, input: &str) -> Value {
    json!({"method":"_grapt/background_work_ended","params":
        {"sessionId":"ses_1","kind":kind,"id":id,"status":status,"inputId":input}})
}

pub(super) fn command(id: &str) -> Value {
    let mut ended = work("command", id, "exited", &format!("msg_shell_result_{id}"));
    ended["params"]["exitCode"] = 7.into();
    ended
}

pub(super) fn helper(operation: &str, status: &str) -> Value {
    let record = format!("msg_delivery_{operation}");
    work("helper", operation, status, &record)
}

/// The agent's text and Grapt's own notifications, in the order sent.
pub(super) fn story(frames: &[Value]) -> Vec<Value> {
    let told = |frame: &Value| {
        let method = frame["method"].as_str()?;
        if method.starts_with("_grapt/") {
            return Some(json!({"method":method,"params":frame["params"]}));
        }
        texts(std::slice::from_ref(frame))
            .first()
            .map(|text| json!(text))
    };
    frames.iter().filter_map(told).collect()
}

/// `story` without what only a client that asked is told.
fn plain(story: Vec<Value>) -> Vec<Value> {
    story.into_iter().filter(Value::is_string).collect()
}

/// Everything sent up to the reply to a request made once all has settled.
pub(super) async fn settled(acp: &mut Acp) -> TestResult<Vec<Value>> {
    tokio::time::sleep(Duration::from_millis(300)).await;
    let request = json!({"jsonrpc":"2.0","id":4,"method":"unknown"});
    write_rpc(&mut acp.input, request).await?;
    frames(acp, 4.into()).await
}

pub(super) fn finished() -> Script {
    let path = "/api/session/ses_1/message/msg_3";
    Script::json("GET", path, 200, r#"{"data":{"finish":"stop"}}"#)
}

/// Turns that answer, fail and are stopped: each is over once, after all that
/// is shown of it. A user's input is no work that ended, whatever it carries,
/// and nor is a record whose name and task differ.
#[tokio::test]
async fn between_prompts_each_background_end_is_told_once_to_who_asked() -> TestResult {
    let error = json!({"error":{"type":"provider.error","message":"no route"}});
    let events = admits(1, RECORD, "synthetic", shell_end("op_1"))
        + &admits(2, "msg_shell_result_op_2", "user", shell_end("op_2"))
        + &admits(3, "msg_shell_result_op_3", "synthetic", shell_end("op_4"))
        + &promoted(4, WAKE)
        + &text(6, "msg_1", "one")
        + &succeeded(8)
        + &admits(9, LATER, "synthetic", helper_wake("sub_9"))
        + &promoted(10, LATER)
        + &text(12, "msg_2", "two")
        + &event("session.execution.failed", 14, error)
        + &promoted(15, "msg_question_wake_3")
        + &text(17, "msg_3", "three")
        + &event(
            "session.execution.interrupted",
            19,
            json!({"reason":"user"}),
        );
    let mut failed = turn(LATER, "failed");
    failed["params"]["error"] = "no route".into();
    let expected = vec![
        command("op_1"),
        json!("one"),
        turn(WAKE, "end_turn"),
        helper("sub_9", "finished"),
        json!("two"),
        json!("[system] Execution failed: no route"),
        failed,
        json!("three"),
        turn("msg_question_wake_3", "cancelled"),
    ];
    for (capabilities, asked) in asks() {
        let root = Scratch::new("acp-background-idle")?;
        let mut after = vec![window(events.clone())];
        for wake in [WAKE, LATER, "msg_question_wake_3"] {
            after.extend([kind(wake, "synthetic"), history(json!([]))]);
        }
        let mut acp = start_as(&root, after, 65_536, capabilities).await?;
        let seen = story(&settled(&mut acp).await?);
        let expected = expected.clone();
        assert_eq!(seen, if asked { expected } else { plain(expected) });
        close(acp).await?;
    }
    Ok(())
}

/// Work that ends while the client's own prompt runs: a command, a helper, and
/// one that ended, and ran again, before the call that started it was read. The
/// prompt's own end is its reply alone, and a Session that is no helper's is
/// nobody's news. Nor is the end of a run that a helper was given later, whose
/// operation the call could not name yet: the wake that follows tells of it.
#[tokio::test]
async fn during_a_prompt_ended_work_is_told_and_the_prompts_own_end_is_not() -> TestResult {
    const WOKEN: &str = "msg_agent_result_wake_sub_3";
    let done = |seq, child| elsewhere("session.execution.succeeded", seq, child, json!({}));
    let queued = json!({"agent_id":"ses_c1","message_id":"msg_f","status":"queued",
        "operation_id":null,"reason":null});
    let stranger = json!({"agent_id":"ses_stranger","operation_id":"sub_4"});
    let error = json!({"error":{"type":"provider.error","message":"no"}});
    let own = connected()
        + &admitted(1)
        + &promoted(2, "msg_inp_1")
        + &spawns(4, "call_1", "ses_c1", "sub_1")
        + &admits(6, RECORD, "synthetic", shell_end("op_1"))
        + &done(1, "ses_stranger")
        + &elsewhere("session.execution.failed", 1, "ses_c1", error)
        + &done(1, "ses_c2")
        + &elsewhere("session.execution.interrupted", 2, "ses_c2", json!({}))
        + &spawns(7, "call_2", "ses_c2", "sub_2")
        + &called(9, "call_3", "followup_task", &queued)
        + &called(11, "call_4", "shell", &stranger)
        + &done(2, "ses_c1")
        + &text(13, "msg_3", "hello back")
        + &succeeded(15)
        + &admits(16, WOKEN, "synthetic", helper_wake("sub_3"))
        + &promoted(17, WOKEN)
        + &text(19, "msg_4", "it is done")
        + &succeeded(21);
    let expected = vec![
        command("op_1"),
        helper("sub_1", "failed"),
        helper("sub_2", "completed"),
        json!("hello back"),
    ];
    let later = vec![
        helper("sub_3", "finished"),
        json!("it is done"),
        turn(WOKEN, "end_turn"),
    ];
    for (capabilities, asked) in asks() {
        let root = Scratch::new("acp-background-prompt")?;
        let after = vec![
            window(String::new()),
            Script::sse_chunks_open("/api/event", vec![own.clone()]),
            Script::json("POST", PROMPT, 200, ADMITTED),
            history(json!([])),
            finished(),
            kind(WOKEN, "synthetic"),
            history(json!([])),
        ];
        let mut acp = start_as(&root, after, 65_536, capabilities).await?;
        write_rpc(&mut acp.input, hello()).await?;
        let seen = frames(&mut acp, 3.into()).await?;
        let reply = seen.last().ok_or("no reply")?;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        let seen = [story(&seen), story(&settled(&mut acp).await?)];
        let expected = [expected.clone(), later.clone()];
        assert_eq!(seen, if asked { expected } else { expected.map(plain) });
        close(acp).await?;
    }
    Ok(())
}

/// Both streams of a hand-over carry the record of a command that ended as the
/// prompt was sent. It is told once, and the background turn that the prompt
/// joins is over before anything of the prompt's is shown.
#[tokio::test]
async fn a_hand_over_tells_of_ended_work_once() -> TestResult {
    let root = Scratch::new("acp-background-hand-over")?;
    let prompted = Arc::new(Notify::new());
    let shared = admits(10, RECORD, "synthetic", shell_end("op_1")) + &admitted(11);
    let own = promoted(12, "msg_inp_1") + &text(14, "msg_3", "hello back") + &succeeded(16);
    let after = vec![
        window(promoted(1, WAKE) + &text(3, "msg_1", "working"))
            .defer_sse(prompted.clone(), shared.clone()),
        kind(WAKE, "synthetic"),
        history(json!([])),
        Script::sse_chunks_open("/api/event", vec![connected() + &shared + &own]),
        Script::json("POST", PROMPT, 200, ADMITTED).signal_response(prompted),
        history(json!([])),
        finished(),
    ];
    let mut acp = told(&root, after).await?;
    assert_eq!(texts(&[frame(&mut acp).await?]), ["working"]);
    write_rpc(&mut acp.input, hello()).await?;
    let mut seen = frames(&mut acp, 3.into()).await?;
    seen.extend(settled(&mut acp).await?);
    let expected = [command("op_1"), turn(WAKE, "end_turn"), json!("hello back")];
    assert_eq!(story(&seen), expected);
    close(acp).await
}

/// The followed turn ends while the window is gone, as do a turn that a record
/// and its wake opened, and a stopped one. History has all of it: each is over
/// once, by its opener and after its text, and their own events, read late,
/// tell nothing again. The command and the helpers ended unseen as well.
#[tokio::test]
async fn what_ended_during_a_disconnect_is_told_from_history_once() -> TestResult {
    let root = Scratch::new("acp-background-gap")?;
    let answer = |id: &str, text: &str| {
        json!({"type":"assistant","id":id,"finish":"stop",
            "content":[{"type":"text","text":text}]})
    };
    let synthetic = |id: &str| json!({"type":"synthetic","id":id});
    let (second, third) = ("msg_shell_wake_2", "msg_question_wake_3");
    let rows = json!([
        synthetic(third),
        answer("msg_2", "second"),
        synthetic(second),
        {"type":"synthetic","id":RECORD,"metadata":shell_end("op_1")},
        answer("msg_1", "working, done"),
        synthetic(WAKE),
    ]);
    let late = admits(20, RECORD, "synthetic", shell_end("op_1"))
        + &elsewhere("session.execution.succeeded", 9, "ses_c1", json!({}))
        + &promoted(21, second)
        + &text(23, "msg_2", "second")
        + &succeeded(25);
    let placed = Arc::new(Notify::new());
    let opened =
        promoted(1, WAKE) + &spawns(3, "call_1", "ses_c1", "sub_1") + &text(5, "msg_1", "working");
    let child = "/api/session/ses_c1/message?order=desc&limit=50";
    let report = json!({"data":[answer("msg_c", "report"), task("ses_c1")]}).to_string();
    let idle = || Script::json("GET", "/api/session/active", 200, r#"{"data":{}}"#);
    let after = vec![
        Script::sse("GET", &WINDOW[4..], &(connected() + &opened)),
        kind(WAKE, "synthetic"),
        history(json!([])),
        window(String::new()).defer_sse(placed.clone(), late),
        idle(),
        Script::json("GET", child, 200, &report),
        history(rows.clone()),
        idle(),
        // What the followed turn is owed, and how it ended.
        history(rows.clone()),
        history(rows.clone()),
        history(rows.clone()),
        history(rows).signal_response(placed),
    ];
    let mut acp = told(&root, after).await?;
    let mut seen = Vec::new();
    while story(&seen).len() < 8 {
        seen.push(frame(&mut acp).await?);
    }
    let expected = [
        json!("working"),
        helper("sub_1", "completed"),
        json!(", done"),
        command("op_1"),
        turn(WAKE, "end_turn"),
        json!("second"),
        turn(RECORD, "end_turn"),
        turn(third, "cancelled"),
    ];
    assert_eq!(story(&seen), expected);
    assert_eq!(story(&settled(&mut acp).await?), Vec::<Value>::new());
    close(acp).await
}

/// The window is lost right between the record that opened a turn and the wake
/// that joined it: that is one turn, over once, under the input that opened
/// it. The record's admission was missed too, so history says what ended.
#[tokio::test]
async fn a_turn_split_by_a_gap_is_over_once() -> TestResult {
    let root = Scratch::new("acp-background-split")?;
    let wake = "msg_shell_wake_2";
    let rows = json!([
        {"type":"assistant","id":"msg_2","finish":"stop","content":[{"type":"text","text":"two"}]},
        {"type":"synthetic","id":wake},
        {"type":"synthetic","id":RECORD},
        {"type":"user","id":"msg_other"},
    ]);
    let record = json!({"data":{"type":"synthetic","id":RECORD,"metadata":shell_end("op_1")}});
    let path = format!("/api/session/ses_1/message/{RECORD}");
    let before = promoted(1, WAKE) + &text(3, "msg_1", "one") + &succeeded(5);
    let opened = event("session.input.promoted", 6, json!({"inputID":RECORD}))
        + &event(
            "session.execution.started",
            7,
            json!({"executionID":"exe_7"}),
        );
    let after = vec![
        Script::sse("GET", &WINDOW[4..], &(connected() + &before + &opened)),
        kind(WAKE, "synthetic"),
        history(json!([])),
        Script::json("GET", path, 200, &record.to_string()),
        kind(RECORD, "synthetic"),
        history(json!([])),
        window(String::new()),
        history(rows.clone()),
        Script::json("GET", "/api/session/active", 200, r#"{"data":{}}"#),
        history(rows.clone()),
        history(rows),
    ];
    let mut acp = told(&root, after).await?;
    let mut seen = Vec::new();
    while story(&seen).len() < 5 {
        seen.push(frame(&mut acp).await?);
    }
    let expected = [
        json!("one"),
        turn(WAKE, "end_turn"),
        command("op_1"),
        json!("two"),
        turn(RECORD, "end_turn"),
    ];
    assert_eq!(story(&seen), expected);
    assert_eq!(story(&settled(&mut acp).await?), Vec::<Value>::new());
    close(acp).await
}
