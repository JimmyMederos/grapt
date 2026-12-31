//! Turns the service wakes an idle Session for, as its ACP client sees them.
use super::acp::duplex_durable;
use super::acp_close::{released, start, Acp, BOUND, WINDOW};
use super::event_stream::connected;
use super::*;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Notify;

pub(super) const WAKE: &str = "msg_shell_wake_1";
pub(super) const HISTORY: &str = "/api/session/ses_1/message?order=desc&limit=50";
pub(super) const PROMPT: &str = "/api/session/ses_1/prompt";
pub(super) const ADMITTED: &str = r#"{"data":{"id":"msg_inp_1"}}"#;

/// One of `ses_1`'s events, as the service frames it.
pub(super) fn event(kind: &str, seq: u64, mut data: Value) -> String {
    data["sessionID"] = "ses_1".into();
    let version = if matches!(
        kind,
        "permission.asked" | "form.created" | "session.tool.success"
    ) {
        2
    } else {
        1
    };
    let id = format!("evt_{seq}");
    let value = if matches!(kind, "session.text.delta" | "session.status") {
        json!({"type":kind,"id":id,"created":1.0,"data":data})
    } else {
        duplex_durable(kind, &id, "ses_1", seq, version, data)
    };
    format!("event: message\r\ndata: {value}\r\n\r\n")
}

pub(super) fn promoted(seq: u64, input: &str) -> String {
    let started = json!({"executionID":format!("exe_{seq}")});
    event("session.input.promoted", seq, json!({"inputID":input}))
        + &event("session.execution.started", seq + 1, started)
}

pub(super) fn admitted(seq: u64) -> String {
    event(
        "session.input.admitted",
        seq,
        json!({"inputID":"msg_inp_1"}),
    )
}

pub(super) fn text(seq: u64, message: &str, delta: &str) -> String {
    let step = json!({"assistantMessageID":message});
    let delta = json!({"assistantMessageID":message,"ordinal":0,"delta":delta});
    event("session.step.started", seq, step) + &event("session.text.delta", seq + 1, delta)
}

/// An edit of `message`'s that waits for approval on behalf of `input`.
pub(super) fn asking(seq: u64, message: &str, input: &str) -> String {
    let call = json!({"assistantMessageID":message,"callID":"call_1","name":"edit"});
    let ask = json!({"id":"per_1","action":"edit","resources":["a.txt"],
        "source":{"messageID":input,"callID":"call_1"}});
    event("session.tool.input.started", seq, call) + &event("permission.asked", seq + 1, ask)
}

pub(super) fn history(rows: Value) -> Script {
    Script::json("GET", HISTORY, 200, &json!({ "data": rows }).to_string())
}

/// What `input` is, as the client asks before it takes a wake or a result's
/// record for the service's own.
pub(super) fn kind(input: &str, kind: &str) -> Script {
    let row = json!({"data":{"type":kind,"id":input}});
    let path = format!("/api/session/ses_1/message/{input}");
    Script::json("GET", path, 200, &row.to_string())
}

/// `ses_1` runs a turn, which the background result `woken_by` opened.
pub(super) fn running(woken_by: Option<&str>) -> Script {
    let mut row = json!({"type":"running","executionID":"exe_1"});
    if let Some(input) = woken_by {
        row["wokenBy"] = input.into();
    }
    let active = json!({"data":{"ses_1":row}});
    Script::json("GET", "/api/session/active", 200, &active.to_string())
}

/// The window of an idle Session: it approves for woken turns, and is no
/// prompt's approver.
pub(super) fn window(events: String) -> Script {
    Script::sse_chunks_open(&WINDOW[4..], vec![connected() + &events])
        .require_header("x-grapt-approver-woken: ses_1")
}

pub(super) async fn frame(acp: &mut Acp) -> TestResult<Value> {
    let mut line = String::new();
    let read = acp.output.read_line(&mut line);
    match tokio::time::timeout(BOUND, read).await {
        Ok(read) => read?,
        // An unscripted request ended the service: say which.
        Err(_) if acp.server.is_finished() => {
            return Err(format!("{:?}", (&mut acp.server).await).into())
        }
        Err(elapsed) => return Err(elapsed.into()),
    };
    Ok(serde_json::from_str(&line)?)
}

/// Every frame up to the first that `last` names by method or id.
pub(super) async fn frames(acp: &mut Acp, last: Value) -> TestResult<Vec<Value>> {
    let mut seen = Vec::new();
    loop {
        seen.push(frame(acp).await?);
        if seen
            .last()
            .is_some_and(|f| f["method"] == last || f["id"] == last)
        {
            return Ok(seen);
        }
    }
}

pub(super) fn texts(frames: &[Value]) -> Vec<&str> {
    let updates = frames.iter().map(|frame| &frame["params"]["update"]);
    let chunks = updates.filter(|update| update["sessionUpdate"] == "agent_message_chunk");
    chunks
        .filter_map(|chunk| chunk["content"]["text"].as_str())
        .collect()
}

pub(super) fn hello() -> Value {
    json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":"ses_1","prompt":[{"type":"text","text":"hello"}]}})
}

pub(super) async fn close(mut acp: Acp) -> TestResult {
    acp.call(9, "session/close", json!({"sessionId":"ses_1"}))
        .await?;
    if acp.server.is_finished() {
        return Err(format!("the service ended: {:?}", acp.server.await).into());
    }
    released(&acp.endpoint, acp.server).await?;
    Ok(())
}

/// The prompt opens its own stream while the woken turn still waits for its
/// approval: the turn keeps both streams' events, each shown once, and any
/// read of history to recover some would be unscripted.
#[tokio::test]
async fn a_woken_turn_is_shown_and_approved_across_a_later_prompt() -> TestResult {
    let root = Scratch::new("acp-woken-shown")?;
    let (prompted, approved) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let forms = event(
        "form.created",
        5,
        json!({"form":{"id":"frm_1","sessionID":"ses_1"}}),
    ) + &event(
        "form.created",
        6,
        json!({"form":{"id":"frm_2","sessionID":"ses_1","metadata":{"delivery":"async"}}}),
    );
    let woken = promoted(1, WAKE) + &text(3, "msg_1", "working") + &forms;
    let edited = event(
        "session.tool.success",
        12,
        json!({"assistantMessageID":"msg_1","callID":"call_1","executed":true,
            "content":[{"type":"text","text":"edited"}]}),
    );
    let rest = edited
        + &text(13, "msg_2", "edit done")
        + &promoted(15, "msg_inp_1")
        + &text(17, "msg_3", "hello back")
        + &event("session.execution.succeeded", 19, json!({}));
    let stream = connected() + &admitted(9) + &text(10, "msg_1", " still");
    let after = vec![
        window(woken + &asking(7, "msg_1", WAKE)).defer_sse(prompted.clone(), admitted(9)),
        kind(WAKE, "synthetic"),
        history(json!([])),
        Script::status("POST", "/api/session/ses_1/form/frm_1/cancel", 204),
        Script::sse_chunks_open("/api/event", vec![stream]).defer_sse(approved.clone(), rest),
        Script::json("POST", PROMPT, 200, ADMITTED).signal_response(prompted),
        Script::status("POST", "/api/session/ses_1/permission/per_1/reply", 204)
            .expect_json(json!({"reply":"once"}))
            .signal_response(approved),
        history(json!([])),
        Script::json(
            "GET",
            "/api/session/ses_1/message/msg_3",
            200,
            r#"{"data":{"finish":"stop"}}"#,
        ),
    ];
    let mut acp = start(&root, after).await?;
    let mut seen = frames(&mut acp, "session/request_permission".into()).await?;
    let ask = seen.pop().ok_or("no permission request")?;
    assert_eq!(ask["params"]["toolCall"]["toolCallId"], "call_1", "{ask}");
    assert_eq!(texts(&seen), ["working"], "{seen:?}");
    write_rpc(&mut acp.input, hello()).await?;
    let still = frame(&mut acp).await?;
    assert_eq!(texts(&[still]), [" still"]);
    let once = json!({"outcome":{"outcome":"selected","optionId":"once"}});
    let answer = json!({"jsonrpc":"2.0","id":ask["id"],"result":once});
    write_rpc(&mut acp.input, answer).await?;
    let seen = frames(&mut acp, 3.into()).await?;
    assert_eq!(texts(&seen), ["edit done", "hello back"], "{seen:?}");
    let done = |f: &&Value| f["params"]["update"]["status"] == "completed";
    assert_eq!(seen.iter().filter(done).count(), 1, "{seen:?}");
    let reply = seen.last().ok_or("no reply")?;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    close(acp).await
}

/// The stop names the wake, and the prompt written right behind the cancel
/// runs. The open request is let go: its late answer reaches no one.
#[tokio::test]
async fn a_cancel_between_prompts_stops_the_woken_turn_and_not_the_next_prompt() -> TestResult {
    let root = Scratch::new("acp-woken-cancel")?;
    let stopped = Arc::new(Notify::new());
    let woken = promoted(1, WAKE) + &text(3, "msg_1", "working") + &asking(5, "msg_1", WAKE);
    let ended = event("session.execution.interrupted", 7, json!({"reason":"user"})) + &admitted(8);
    let stream = connected()
        + &admitted(8)
        + &promoted(9, "msg_inp_1")
        + &text(11, "msg_2", "hello back")
        + &event("session.execution.succeeded", 13, json!({}));
    let after = vec![
        window(woken)
            .require_header("x-grapt-approver-questions: wait")
            .defer_sse(stopped.clone(), ended),
        kind(WAKE, "synthetic"),
        history(json!([])),
        Script::status("POST", "/api/session/ses_1/interrupt", 204)
            .expect_json(json!({"resumePending":true,"inputID":WAKE}))
            .signal_response(stopped),
        Script::sse_chunks_open("/api/event", vec![stream]),
        Script::json("POST", PROMPT, 200, ADMITTED),
        history(json!([])),
        Script::json(
            "GET",
            "/api/session/ses_1/message/msg_2",
            200,
            r#"{"data":{"finish":"stop"}}"#,
        ),
    ];
    let mut acp = start(&root, after).await?;
    let seen = frames(&mut acp, "session/request_permission".into()).await?;
    let ask = seen.last().ok_or("no permission request")?["id"].clone();
    let cancel = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"ses_1"}});
    write_rpc(&mut acp.input, cancel).await?;
    write_rpc(&mut acp.input, hello()).await?;
    let seen = frames(&mut acp, 3.into()).await?;
    assert_eq!(texts(&seen), ["hello back"], "{seen:?}");
    let reply = seen.last().ok_or("no reply")?;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    let late = json!({"outcome":{"outcome":"selected","optionId":"once"}});
    write_rpc(
        &mut acp.input,
        json!({"jsonrpc":"2.0","id":ask,"result":late}),
    )
    .await?;
    close(acp).await
}

/// Another client's prompt runs on the shared Session: this client is shown
/// none of it, asked nothing for it, and its cancel stops nothing (a stop or
/// a reply would be unscripted). The wake that follows is shown.
#[tokio::test]
async fn another_clients_prompt_is_neither_shown_nor_stopped() -> TestResult {
    let root = Scratch::new("acp-woken-foreign")?;
    let (read, answer) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let resume = Arc::new(Notify::new());
    let theirs =
        promoted(1, "msg_other") + &text(3, "msg_1", "theirs") + &asking(5, "msg_1", "msg_other");
    let ours = event("session.execution.succeeded", 7, json!({}))
        + &promoted(8, WAKE)
        + &text(10, "msg_2", "ours");
    let after = vec![
        window(theirs).defer_sse(resume.clone(), ours),
        history(json!([{"type":"user","id":"msg_other"}]))
            .hold_response(read.clone(), answer.clone()),
        kind(WAKE, "synthetic"),
        history(json!([])),
    ];
    let mut acp = start(&root, after).await?;
    tokio::time::timeout(BOUND, read.notified()).await?;
    answer.notify_one();
    let cancel = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"ses_1"}});
    write_rpc(&mut acp.input, cancel).await?;
    let synced = json!({"jsonrpc":"2.0","id":4,"method":"unknown"});
    write_rpc(&mut acp.input, synced).await?;
    let seen = frames(&mut acp, 4.into()).await?;
    assert_eq!(seen.len(), 1, "{seen:?}");
    resume.notify_one();
    let first = frame(&mut acp).await?;
    assert_eq!(texts(&[first]), ["ours"]);
    close(acp).await
}

/// The run a prompt left due starts on a result's record with no wake: it is
/// shown, and a cancel stops it by the record. One that also took another
/// client's prompt is that client's.
#[tokio::test]
async fn a_run_a_result_record_opens_is_followed_unless_another_prompt_joins() -> TestResult {
    let root = Scratch::new("acp-woken-record")?;
    let record = "msg_shell_result_1";
    let reads =
        |seq, input: &str| event("session.input.promoted", seq, json!({ "inputID": input }));
    let runs = |seq| {
        event(
            "session.execution.started",
            seq,
            json!({"executionID":"exe_1"}),
        )
    };
    let theirs = reads(1, record)
        + &reads(2, "msg_other")
        + &runs(3)
        + &text(4, "msg_1", "theirs")
        + &event("session.execution.succeeded", 6, json!({}));
    let mail = "msg_mail_1";
    let ours = reads(7, record) + &runs(8) + &text(9, "msg_2", "ours") + &asking(11, "msg_2", mail);
    let stopped = Arc::new(Notify::new());
    let ended = event(
        "session.execution.interrupted",
        13,
        json!({"reason":"user"}),
    );
    let after = vec![
        window(theirs + &ours).defer_sse(stopped.clone(), ended),
        kind("msg_other", "user"),
        kind(record, "synthetic"),
        history(json!([])),
        // The input this approval is for was not seen joining the turn, and
        // did.
        history(json!([
            {"type":"assistant","id":"msg_2"},
            {"type":"synthetic","id":mail},
            {"type":"synthetic","id":record},
        ])),
        running(Some(record)),
        Script::status("POST", "/api/session/ses_1/interrupt", 204)
            .expect_json(json!({"resumePending":true,"inputID":record}))
            .signal_response(stopped),
    ];
    let mut acp = start(&root, after).await?;
    let seen = frames(&mut acp, "session/request_permission".into()).await?;
    assert_eq!(texts(&seen), ["ours"], "{seen:?}");
    let cancel = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"ses_1"}});
    write_rpc(&mut acp.input, cancel).await?;
    close(acp).await
}
