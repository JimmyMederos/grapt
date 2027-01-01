//! `_grapt/api`: who it opens for, what it refuses before anything is sent,
//! and that what the service did is told as it was, once.
use super::acp_close::{start_as, start_within, Acp, BOUND};
use super::acp_woken::{admitted, close, frames, history, promoted, text};
use super::event_stream::connected;
use super::*;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Notify;

const DOOR: &str = "_grapt/api";
const MESSAGES: &str = "/api/session/ses_1/message";
/// The most one line of output may be, its newline included.
const LINE: usize = 262_144;

/// What `initialize` says of the door: the operations it offers, and no more.
pub(super) fn advertised() -> Value {
    json!({"dto": "grapt.api.dto.v1", "operations": [
        "grapt.session.rewind.preview", "grapt.session.rewind",
        "grapt.session.undo.preview", "grapt.session.undo",
        "grapt.session.redo.preview", "grapt.session.redo",
        "v2.message.list", "grapt.instructions.inspect", "grapt.session.context"
    ]})
}

fn asking(value: Value) -> Value {
    json!({"_meta": {"grapt/api": value}})
}

async fn open(root: &Scratch, after: Vec<Script>) -> TestResult<Acp> {
    start_as(root, after, 65_536, asking(json!(true))).await
}

async fn call(acp: &mut Acp, operation: &str, rest: Value) -> TestResult<Value> {
    let mut params = json!({"sessionId": "ses_1", "operation": operation});
    for (key, value) in rest.as_object().into_iter().flatten() {
        params[key] = value.clone();
    }
    acp.call(5, DOOR, params).await
}

/// The client never asked, or asked for something else: the method is one
/// Grapt does not know, in the same bytes as any other.
#[tokio::test]
async fn the_door_is_unknown_to_a_client_that_did_not_ask() -> TestResult {
    let root = Scratch::new("acp-door-shut")?;
    let shut = [
        json!(false),
        json!(null),
        json!("true"),
        json!(1),
        json!([]),
    ];
    let shut = shut.into_iter().map(asking);
    for capabilities in [json!({}), json!({"_meta": {}})].into_iter().chain(shut) {
        let mut acp = start_as(&root, Vec::new(), 65_536, capabilities.clone()).await?;
        let mut lines = Vec::new();
        for method in [DOOR, "_other/api"] {
            let params = json!({"sessionId": "ses_1", "operation": "v2.message.list"});
            let request = json!({"jsonrpc":"2.0","id":5,"method":method,"params":params});
            write_rpc(&mut acp.input, request).await?;
            let mut line = String::new();
            tokio::time::timeout(BOUND, acp.output.read_line(&mut line)).await??;
            lines.push(line.replace(method, ""));
        }
        assert_eq!(lines[0], lines[1], "{capabilities}");
        let refused: Value = serde_json::from_str(&lines[0])?;
        assert_eq!(refused["error"]["code"], -32601, "{capabilities}");
        close(acp).await?;
    }
    for open in [json!({}), json!({"events": false, "forms": false})] {
        let empty = Script::json("GET", MESSAGES, 200, r#"{"data":[]}"#);
        let mut acp = start_as(&root, vec![empty], 65_536, asking(open)).await?;
        let listed = call(&mut acp, "v2.message.list", json!({})).await?;
        let body = json!({"status": 200, "body": {"data": []}});
        assert_eq!(listed["result"], body);
        close(acp).await?;
    }
    Ok(())
}

/// Nothing here is scripted, so a call that reached the service would end it.
#[tokio::test]
async fn what_the_door_does_not_offer_is_refused_before_anything_is_sent() -> TestResult {
    let root = Scratch::new("acp-door-refused")?;
    let mut acp = open(&root, Vec::new()).await?;
    for closed in [
        "v2.credential.list",
        "v2.credential.update",
        "v2.credential.remove",
        "v2.integration.list",
        "v2.integration.connect.key",
        "v2.integration.connect.oauth",
        "grapt.auth.status",
        "grapt.config.importHooks",
        "v2.mcp.list",
        "v2.mcp.auth.start",
        "grapt.mcp.replace",
        "v2.session.stateengine.capability.put",
        "v2.session.stateengine.notice",
        "v2.session.shell",
        "v2.session.remove",
        "v2.session.compact",
        "v2.session.get",
        "v2.session.message",
        "grapt.session.snapshot",
        "v2.session.form.list",
        "v2.session.form.reply",
        "v2.session.permission.list",
        "v2.session.permission.reply",
        "v2.session.preset",
        "v2.session.subagentModel.get",
        "v2.session.subagentModel.set",
        "v2.session.switchModel",
        "v2.model.list",
        "/api/session/ses_1/message",
        "GET /api/session/ses_1/message",
        "v2.message.list ",
        "",
    ] {
        let refused = call(&mut acp, closed, json!({})).await?;
        assert_eq!(refused["error"]["code"], -32602, "{closed}: {refused}");
        assert_eq!(refused["error"]["message"], "operation is not offered");
        assert_eq!(refused["error"]["data"], json!({"operation": closed}));
    }
    for session in ["ses_2", "ses_1/../ses_2", ""] {
        let refused = call(&mut acp, "v2.message.list", json!({"sessionId": session})).await?;
        assert_eq!(refused["error"]["code"], -32602, "{session}: {refused}");
    }
    for (operation, malformed) in [
        ("v2.message.list", json!({"id": "msg_1"})),
        (
            "v2.message.list",
            json!({"query": {"diagnostics": "cache"}}),
        ),
        ("v2.message.list", json!({"query": []})),
        ("v2.message.list", json!({"query": {"limit": [5]}})),
        (
            "v2.message.list",
            json!({"query": {"cursor": "c".repeat(4_097)}}),
        ),
        ("v2.message.list", json!({"body": {}})),
        ("v2.message.list", json!({"path": "/api/session"})),
        ("v2.message.list", json!({"next": "part_1"})),
        ("grapt.session.context", json!({"query": {"limit": 1}})),
        ("grapt.session.undo", json!({"query": {"force": "1"}})),
    ] {
        let refused = call(&mut acp, operation, malformed.clone()).await?;
        assert_eq!(refused["error"]["code"], -32602, "{malformed}: {refused}");
    }
    for params in [
        json!([]),
        json!({}),
        json!({"next": "part_1"}),
        json!({"next": null}),
    ] {
        let refused = acp.call(5, DOOR, params.clone()).await?;
        assert_eq!(refused["error"]["code"], -32602, "{params}: {refused}");
    }
    close(acp).await?;
    Ok(())
}

/// Each operation reaches its own route, with the query and body it was
/// given, and a refusal is an answer like any other.
#[tokio::test]
async fn every_answer_of_the_service_passes_through_as_it_was() -> TestResult {
    let root = Scratch::new("acp-door-through")?;
    let routes = [
        (
            "grapt.session.rewind.preview",
            "POST",
            "/rewind/preview",
            409,
        ),
        ("grapt.session.rewind", "POST", "/rewind", 200),
        ("grapt.session.undo.preview", "POST", "/undo/preview", 404),
        ("grapt.session.undo", "POST", "/undo", 500),
        ("grapt.session.redo.preview", "POST", "/redo/preview", 200),
        ("grapt.session.redo", "POST", "/redo", 503),
        (
            "v2.message.list",
            "GET",
            "/message?cursor=a%2Fb&limit=5",
            400,
        ),
        (
            "grapt.instructions.inspect",
            "GET",
            "/instructions/inspect",
            200,
        ),
        ("grapt.session.context", "GET", "/context", 401),
    ];
    let given = json!({"inputID": "msg_1", "target": "a\u{1}\"é"});
    let scripts = routes
        .iter()
        .enumerate()
        .map(|(at, (_, method, route, status))| {
            let body = json!({"error": {"message": "what it said"}, "at": at}).to_string();
            let path = format!("/api/session/ses_1{route}");
            let script = Script::json(*method, path, *status, &body);
            match (*method, *route) {
                // A preview given no body sends the empty one it takes.
                ("POST", "/redo/preview") => script.expect_json(json!({})),
                ("POST", _) => script.expect_json(given.clone()),
                _ => script,
            }
        });
    let plain = Script::status("GET", MESSAGES, 502);
    let mut acp = open(&root, scripts.chain([plain]).collect()).await?;
    for (at, (operation, method, route, status)) in routes.iter().enumerate() {
        let rest = match (*method, *route) {
            ("POST", "/redo/preview") => json!({"id": null, "query": null, "body": null}),
            ("POST", _) => json!({"body": given, "query": {}}),
            ("GET", route) if route.contains('?') => {
                json!({"query": {"limit": 5, "cursor": "a/b"}, "_meta": {}})
            }
            _ => json!({}),
        };
        let answer = call(&mut acp, operation, rest).await?;
        let said = json!({"error": {"message": "what it said"}, "at": at});
        assert_eq!(answer["result"], json!({"status": status, "body": said}));
    }
    let empty = call(&mut acp, "v2.message.list", json!({})).await?;
    assert_eq!(empty["result"], json!({"status": 502, "body": null}));
    close(acp).await
}

/// The service did what it was asked and its answer was lost: the client
/// hears that the outcome is unknown, no second request is sent, and what it
/// asks next says what became of the first.
#[tokio::test]
async fn a_lost_answer_is_unknown_and_never_asked_for_again() -> TestResult {
    let root = Scratch::new("acp-door-lost")?;
    let path = |route: &str| format!("/api/session/ses_1/{route}");
    let moved =
        r#"{"data":{"sessionID":"ses_1","messageID":"msg_0","tip":"evt_9","prompt":"one"}}"#;
    let undone = r#"{"data":{"target":"evt_2"}}"#;
    let mut acp = open(
        &root,
        vec![
            Script::json("POST", path("rewind"), 200, "{}").lose_response(),
            Script::json("POST", path("rewind/preview"), 200, moved),
            Script::json("POST", path("undo"), 200, "{}").lose_response(),
            Script::json("POST", path("undo/preview"), 200, undone),
            Script::json("GET", path("context"), 200, "{}").lose_response(),
        ],
    )
    .await?;
    let unknown = json!({"status": null, "outcome": "unknown"});
    for (sent, preview, truth) in [
        (
            "grapt.session.rewind",
            "grapt.session.rewind.preview",
            moved,
        ),
        ("grapt.session.undo", "grapt.session.undo.preview", undone),
    ] {
        let lost = call(&mut acp, sent, json!({"body": {}})).await?;
        assert_eq!(lost["result"], unknown, "{lost}");
        let after = call(&mut acp, preview, json!({"body": {"prompts": 1}})).await?;
        let truth: Value = serde_json::from_str(truth)?;
        assert_eq!(after["result"], json!({"status": 200, "body": truth}));
    }
    let lost = call(&mut acp, "grapt.session.context", json!({})).await?;
    assert_eq!(lost["result"], unknown, "{lost}");
    close(acp).await?;

    // A service that is gone was never sent the call: a fault, not a doubt.
    let mut acp = open(&root, Vec::new()).await?;
    acp.server.abort();
    let _aborted = (&mut acp.server).await;
    let unsent = call(&mut acp, "grapt.session.rewind", json!({"body": {}})).await?;
    let message = unsent["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("nothing was sent"), "{unsent}");
    Ok(())
}

/// Read a long answer to its end, checking every line on the way.
async fn read_through(acp: &mut Acp, mut params: Value) -> TestResult<(String, Vec<String>)> {
    let (mut joined, mut tokens) = (String::new(), Vec::new());
    loop {
        let request = json!({"jsonrpc":"2.0","id":5,"method":DOOR,"params":params});
        write_rpc(&mut acp.input, request).await?;
        let mut line = String::new();
        tokio::time::timeout(BOUND, acp.output.read_line(&mut line)).await??;
        assert!(line.len() < LINE, "a line of {} bytes", line.len());
        let answer: Value = serde_json::from_str(&line)?;
        let result = &answer["result"];
        assert_eq!(result["status"], 200, "{}", answer["error"]);
        joined += result["part"].as_str().ok_or("no part")?;
        let Some(next) = result["next"].as_str() else {
            assert_eq!(result["next"], Value::Null);
            return Ok((joined, tokens));
        };
        tokens.push(next.to_owned());
        params = json!({ "next": next });
    }
}

#[tokio::test]
async fn an_answer_past_one_line_comes_in_parts_that_join_to_it() -> TestResult {
    let root = Scratch::new("acp-door-parts")?;
    // Every character that escaping or a byte cut could break, far past a line.
    let long = json!({"data": ["é漢🦀\"\\\n\u{1}".repeat(40_000)]}).to_string();
    let script = || Script::json("GET", MESSAGES, 200, &long);
    let mut acp = open(&root, vec![script(), script()]).await?;
    let list = json!({"sessionId": "ses_1", "operation": "v2.message.list"});
    let (joined, tokens) = read_through(&mut acp, list.clone()).await?;
    assert!(joined == long && tokens.len() > 2, "{}", tokens.len());
    for spent in tokens {
        let again = acp.call(5, DOOR, json!({ "next": spent })).await?;
        assert_eq!(again["error"]["code"], -32602, "{again}");
    }
    let first = acp.call(5, DOOR, list).await?;
    let held = first["result"]["next"].as_str().ok_or("no token")?;
    acp.call(6, "session/close", json!({"sessionId": "ses_1"}))
        .await?;
    let after = acp.call(5, DOOR, json!({ "next": held })).await?;
    assert_eq!(
        after["error"]["code"], -32602,
        "outlived its session: {after}"
    );
    close(acp).await
}

/// A Session closed and attached again is another attachment: what the first
/// one asked for, answered only now, is neither given in parts to the second
/// nor left where its client could go on reading it.
#[tokio::test]
async fn a_call_from_before_a_close_hands_nothing_to_the_next_attachment() -> TestResult {
    let root = Scratch::new("acp-door-generation")?;
    let cwd = root.path().to_string_lossy().replace('\\', "/");
    let long = json!({"data": ["x".repeat(LINE * 2)]}).to_string();
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let small = Arc::new(Notify::new());
    let record = json!({"data":{"id":"ses_1","title":"ACP","location":{"directory":cwd},
        "agent":"build","model":{"providerID":"vendor","id":"model"}}});
    let mut scripts = vec![
        Script::json("GET", MESSAGES, 200, &long),
        Script::json("GET", "/api/session/ses_1/context", 200, &long)
            .hold_response(Arc::clone(&arrived), Arc::clone(&release)),
        Script::json("POST", "/api/session/ses_1/undo/preview", 200, "{}")
            .hold_response(Arc::clone(&small), Arc::clone(&release)),
        Script::json("GET", "/api/session/ses_1", 200, &record.to_string()),
        super::acp::replaced_mcp("ses_1", json!([])),
        Script::json("GET", MESSAGES, 200, &long),
    ];
    scripts.extend(super::event_stream::session_scripts(&cwd));
    scripts.pop();
    let mut acp = open(&root, scripts).await?;
    let first = call(&mut acp, "v2.message.list", json!({})).await?;
    let stale = first["result"]["next"].as_str().ok_or("no token")?;
    for (id, operation, arrived) in [
        (20, "grapt.session.context", &arrived),
        (21, "grapt.session.undo.preview", &small),
    ] {
        let params = json!({"sessionId": "ses_1", "operation": operation});
        let waiting = json!({"jsonrpc":"2.0","id":id,"method":DOOR,"params":params});
        write_rpc(&mut acp.input, waiting).await?;
        tokio::time::timeout(BOUND, arrived.notified()).await?;
    }

    let named = json!({"sessionId": "ses_1"});
    acp.call(6, "session/close", named.clone()).await?;
    let detached = acp.call(7, DOOR, json!({ "next": stale })).await?;
    assert_eq!(detached["error"]["code"], -32602, "{detached}");
    let again = json!({"sessionId": "ses_1", "cwd": cwd, "mcpServers": []});
    let resumed = acp.call(8, "session/resume", again).await?;
    assert!(resumed.get("error").is_none(), "{resumed}");
    release.notify_waiters();
    let unknown = json!({"status": null, "outcome": "unknown"});
    let mut late = std::collections::BTreeSet::new();
    while late.len() < 2 {
        let answer = super::acp_woken::frame(&mut acp).await?;
        // One would have come in parts and one whole.
        if let Some(id) = answer["id"].as_i64() {
            assert_eq!(answer["result"], unknown, "the second attachment: {id}");
            late.insert(id);
        }
    }

    let stale = acp.call(9, DOOR, json!({ "next": stale })).await?;
    assert_eq!(stale["error"]["code"], -32602, "{stale}");
    let list = json!({"sessionId": "ses_1", "operation": "v2.message.list"});
    let (joined, _) = read_through(&mut acp, list).await?;
    assert!(joined == long, "the second attachment cannot read its own");
    close(acp).await
}

/// A body laid out over lines of its own is still one line of the protocol,
/// and one of many small elements comes whole while it fits there.
#[tokio::test]
async fn a_body_that_fits_comes_whole_in_one_line() -> TestResult {
    let root = Scratch::new("acp-door-whole")?;
    let dense = format!("{{\"data\":[{}]}}", vec!["1"; LINE / 2 - 60].join(","));
    let laid_out = "{\r\n  \"data\": [\n    \"a \\n b\"\n  ]\n}\n";
    let bodies = [dense.as_str(), laid_out];
    let scripts = bodies.map(|body| Script::json("GET", MESSAGES, 200, body));
    let mut acp = open(&root, scripts.into()).await?;
    for body in bodies {
        let answer = call(&mut acp, "v2.message.list", json!({})).await?;
        let sent: Value = serde_json::from_str(body)?;
        assert!(answer["result"]["body"] == sent, "{} bytes", body.len());
        assert_eq!(answer["result"]["status"], 200);
    }
    close(acp).await
}

/// A refusal is one whether or not its body could be read, while a success
/// cut short leaves what was done unknown.
#[tokio::test]
async fn a_refusal_keeps_its_status_when_its_body_cannot_be_read() -> TestResult {
    let root = Scratch::new("acp-door-unread")?;
    let path = "/api/session/ses_1/rewind";
    let oversized = "x".repeat(16 * 1_024 * 1_024 + 1);
    let unread = |status| json!({"status": status, "body": null});
    let unknown = json!({"status": null, "outcome": "unknown"});
    let answers = [
        (
            Script::json("POST", path, 409, "{}").cut_short(),
            unread(409),
        ),
        (Script::json("POST", path, 400, &oversized), unread(400)),
        // Within what is read, and past what its text may take.
        (
            Script::json("POST", path, 500, &"\u{1}".repeat(6 * 1_024 * 1_024)),
            unread(500),
        ),
        (
            Script::json("POST", path, 200, "{}").cut_short(),
            unknown.clone(),
        ),
        (Script::json("POST", path, 200, &oversized), unknown),
    ];
    let (scripts, told): (Vec<_>, Vec<_>) = answers.into_iter().unzip();
    let mut acp = open(&root, scripts).await?;
    for told in told {
        let answer = call(&mut acp, "grapt.session.rewind", json!({"body": {}})).await?;
        assert_eq!(answer["result"], told, "{answer}");
    }
    close(acp).await
}

/// Nothing is scripted for the call, so one that was sent would end this.
#[tokio::test]
async fn a_body_past_the_request_bound_is_a_fault_and_never_sent() -> TestResult {
    let root = Scratch::new("acp-door-unsent")?;
    let mut values = CliLimits::production().values();
    values.stdin_bytes = 4_096;
    let limits = CliLimits::try_new(values)?;
    let mut acp = start_within(&root, Vec::new(), 65_536, asking(json!(true)), limits).await?;
    let body = json!({"body": {"messageID": "x".repeat(4_096)}});
    let refused = call(&mut acp, "grapt.session.rewind", body).await?;
    let message = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("nothing was sent"), "{refused}");
    close(acp).await
}

/// Under the least room there is for the protocol's own requests, a door full
/// of calls the service sits on holds up neither a prompt nor its cancel.
#[tokio::test]
async fn calls_that_wait_hold_up_neither_a_prompt_nor_a_cancel() -> TestResult {
    let root = Scratch::new("acp-door-full")?;
    let mut values = CliLimits::production().values();
    values.acp_inflight = 1;
    let (release, stopped) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let arrived: Vec<_> = (0..8).map(|_| Arc::new(Notify::new())).collect();
    let mut scripts: Vec<_> = arrived
        .iter()
        .map(|arrived| {
            Script::json("GET", "/api/session/ses_1/context", 200, "{}")
                .hold_response(Arc::clone(arrived), Arc::clone(&release))
        })
        .collect();
    let stream = connected() + &admitted(1) + &promoted(2, "msg_inp_1") + &text(4, "msg_1", "hi");
    let ended =
        super::acp_woken::event("session.execution.interrupted", 6, json!({"reason":"user"}));
    scripts.extend([
        Script::sse_chunks_open("/api/event", vec![stream]).defer_sse(stopped.clone(), ended),
        Script::json(
            "POST",
            "/api/session/ses_1/prompt",
            200,
            r#"{"data":{"id":"msg_inp_1"}}"#,
        ),
        Script::status("POST", "/api/session/ses_1/interrupt", 204).signal_response(stopped),
        history(json!([])).optional(),
    ]);
    let limits = CliLimits::try_new(values)?;
    let mut acp = start_within(&root, scripts, 65_536, asking(json!({})), limits).await?;
    let params = json!({"sessionId": "ses_1", "operation": "grapt.session.context"});
    for id in 10..18 {
        let request = json!({"jsonrpc":"2.0","id":id,"method":DOOR,"params":params});
        write_rpc(&mut acp.input, request).await?;
    }
    for arrived in &arrived {
        tokio::time::timeout(BOUND, arrived.notified()).await?;
    }
    let ninth = acp.call(18, DOOR, params).await?;
    assert_eq!(ninth["error"]["data"], json!({"maximum": 8}), "{ninth}");
    write_rpc(&mut acp.input, super::acp_woken::hello()).await?;
    frames(&mut acp, "session/update".into()).await?;
    let cancel = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"ses_1"}});
    write_rpc(&mut acp.input, cancel).await?;
    let seen = frames(&mut acp, 3.into()).await?;
    let reply = seen.last().ok_or("no reply")?;
    assert_eq!(reply["result"]["stopReason"], "cancelled", "{reply}");
    release.notify_waiters();
    let mut answered = std::collections::BTreeSet::new();
    while answered.len() < 8 {
        let answer = super::acp_woken::frame(&mut acp).await?;
        let whole = json!({"status": 200, "body": {}});
        assert_eq!(answer["result"], whole, "{answer}");
        answered.insert(answer["id"].as_i64());
    }
    close(acp).await
}
