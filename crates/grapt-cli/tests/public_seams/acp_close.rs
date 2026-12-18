//! An attached Session holds a window lease for exactly as long as it stays
//! attached, so the service can stop a turn its ACP client left behind.
use super::event_stream::session_scripts;
use super::*;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncReadExt, DuplexStream};

const WINDOW: &str = "GET /api/event?session=ses_1";
/// A request the test sends itself once the client should hold no window.
const SENTINEL: &str = "/fixture/windows-released";
const BOUND: Duration = Duration::from_secs(10);

/// A served ACP connection; `created` is its `session/new` reply.
struct Acp {
    endpoint: String,
    server: tokio::task::JoinHandle<TestResult<Vec<String>>>,
    task: tokio::task::JoinHandle<Result<(), AcpConnectionError>>,
    input: DuplexStream,
    output: BufReader<DuplexStream>,
    created: Value,
}

impl Acp {
    async fn call(&mut self, id: i64, method: &str, params: Value) -> TestResult<Value> {
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        write_rpc(&mut self.input, request).await?;
        tokio::time::timeout(BOUND, read_rpc_response(&mut self.output, id)).await?
    }
}

#[tokio::test]
async fn acp_keeps_one_window_across_a_repeated_resume_until_the_session_closes() -> TestResult {
    let root = Scratch::new("acp-window-resume")?;
    let cwd = root.path().to_string_lossy().replace('\\', "/");
    let record = format!(
        r#"{{"data":{{"id":"ses_1","title":"ACP","location":{{"directory":"{cwd}"}},"agent":"build","model":{{"providerID":"vendor","id":"model"}}}}}}"#
    );
    let mut after = vec![Script::json("GET", "/api/session/ses_1", 200, &record)];
    after.extend(session_scripts(&cwd));
    after.pop();
    // Closing an idle window detaches it; an interrupt would be unscripted.
    let mut acp = start(&root, after).await?;
    let created = &acp.created["result"]["sessionId"];
    assert_eq!(created, "ses_1", "{}", acp.created);
    let params = json!({"sessionId":"ses_1","cwd":cwd});
    let resumed = acp.call(3, "session/resume", params).await?;
    assert!(resumed.get("error").is_none(), "{resumed}");
    let params = json!({"sessionId":"ses_1"});
    acp.call(4, "session/close", params).await?;
    let requests = released(&acp.endpoint, acp.server).await?;
    let windows = requests.iter().filter(|request| *request == WINDOW).count();
    assert_eq!(windows, 1, "{requests:?}");
    Ok(())
}

#[tokio::test]
async fn acp_releases_every_window_when_the_connection_ends() -> TestResult {
    let root = Scratch::new("acp-window-eof")?;
    let acp = start(&root, Vec::new()).await?;
    drop(acp.input);
    tokio::time::timeout(BOUND, acp.task).await???;
    let requests = released(&acp.endpoint, acp.server).await?;
    assert!(requests.contains(&WINDOW.to_owned()), "{requests:?}");
    Ok(())
}

#[tokio::test]
async fn acp_refuses_to_attach_a_session_whose_window_is_refused() -> TestResult {
    let root = Scratch::new("acp-window-refused")?;
    let refused = Script::json("GET", &WINDOW[4..], 503, r#"{"error":"busy"}"#);
    let rollback = Script::status("DELETE", "/api/session/ses_1?if_unmodified=1", 400);
    let mut acp = start(&root, vec![refused, rollback]).await?;
    let fault = acp.created["error"]["message"].as_str().unwrap_or_default();
    assert!(fault.contains("did not hold a window"), "{}", acp.created);
    let text = json!([{"type":"text","text":"hello"}]);
    let params = json!({"sessionId":"ses_1","prompt":text});
    let prompted = acp.call(3, "session/prompt", params).await?;
    assert!(
        prompted.get("error").is_some(),
        "a windowless Session prompted: {prompted}"
    );
    released(&acp.endpoint, acp.server).await?;
    Ok(())
}

/// Ask the server, after everything the client did, to confirm that every
/// window it opened has closed; then return what it served.
async fn released(
    endpoint: &str,
    server: tokio::task::JoinHandle<TestResult<Vec<String>>>,
) -> TestResult<Vec<String>> {
    let address = endpoint.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let request =
        format!("GET {SENTINEL} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut reply = String::new();
    tokio::time::timeout(BOUND, stream.read_to_string(&mut reply)).await??;
    let mut served = tokio::time::timeout(BOUND, server).await???;
    if !reply.starts_with("HTTP/1.1 204") {
        return Err(format!("the window check was not answered: {reply:?}").into());
    }
    served.retain(|request| !request.contains("/api/session"));
    Ok(served)
}

/// Serve ACP, initialize it and ask for `ses_1`, scripting `after` for what
/// the test does next.
async fn start(root: &Scratch, after: Vec<Script>) -> TestResult<Acp> {
    let cwd = root.path().to_string_lossy().replace('\\', "/");
    let mut scripts = session_scripts(&cwd);
    scripts.extend(after);
    let mut acp = connect(scripts).await?;
    acp.created = acp
        .call(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await?;
    Ok(acp)
}

async fn connect(mut scripts: Vec<Script>) -> TestResult<Acp> {
    scripts.push(Script::status("GET", SENTINEL, 204).require_windows_closed());
    let (endpoint, server) = spawn_server(scripts).await?;
    let (stdin, input) = tokio::io::duplex(65_536);
    let (stdout, client_output) = tokio::io::duplex(65_536);
    let (client, stderr) = (client(&endpoint)?, tokio::io::sink());
    let limits = CliLimits::production();
    let serving = serve_acp(client, stdin, stdout, stderr, limits);
    let (task, output) = (tokio::spawn(serving), BufReader::new(client_output));
    let created = Value::Null;
    let mut acp = Acp {
        endpoint,
        server,
        task,
        input,
        output,
        created,
    };
    let info = json!({"name":"fixture","version":"1"});
    let init = json!({"protocolVersion":1,"clientCapabilities":{},"clientInfo":info});
    acp.call(1, "initialize", init).await?;
    Ok(acp)
}

#[tokio::test]
async fn capacity_retries_and_refused_close_revoke_the_live_prompt() -> TestResult {
    let root = Scratch::new("acp-borrow")?;
    let connected = super::event_stream::connected();
    let mut acp = start(
        &root,
        vec![
            Script::status("GET", "/api/event", 503).require_windows_closed(),
            Script::sse("GET", "/api/event", &connected),
            Script::json(
                "POST",
                "/api/session/ses_1/prompt",
                200,
                r#"{"data":{"id":"msg_inp_1"}}"#,
            ),
            Script::json("GET", "/api/event", 503, r#"{"error":"busy"}"#),
            Script::sse_chunks_open("/api/event", vec![connected])
                .require_header("x-grapt-approver: ses_1"),
            Script::json(
                "GET",
                "/api/session/active",
                200,
                r#"{"data":{"ses_1":{"type":"running"}}}"#,
            ),
            Script::json(
                "GET",
                "/api/session/ses_1/message?order=desc&limit=50",
                200,
                r#"{"data":[{"type":"user","id":"msg_inp_1"}]}"#,
            ),
            Script::json("GET", "/api/session/ses_1/permission", 200,
                r#"{"data":[{"id":"per_1","status":"pending","action":"edit","resources":["file"]}]}"#),
            Script::json("GET", "/api/session/ses_1/message?order=desc&limit=50", 200,
                r#"{"data":[{"type":"user","id":"msg_inp_1"}]}"#),
            Script::status("POST", "/api/session/ses_1/interrupt", 503),
        ],
    )
    .await?;
    write_rpc(&mut acp.input, json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"ses_1","prompt":[{"type":"text","text":"hello"}]}})).await?;
    let mut line = String::new();
    tokio::time::timeout(BOUND, acp.output.read_line(&mut line)).await??;
    assert_eq!(
        serde_json::from_str::<Value>(&line)?["method"],
        "session/request_permission"
    );
    write_rpc(
        &mut acp.input,
        json!({"jsonrpc":"2.0","id":4,"method":"session/close","params":{"sessionId":"ses_1"}}),
    )
    .await?;
    let mut replies = std::collections::BTreeMap::new();
    for _ in 0..2 {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), acp.output.read_line(&mut line)).await??;
        let reply: Value = serde_json::from_str(&line)?;
        replies.insert(reply["id"].as_i64().ok_or("response id")?, reply);
    }
    // The close revokes the live prompt, but its stop was refused: the run
    // may go on under another window, so the turn is never called cancelled.
    assert_eq!(replies[&3]["result"], Value::Null, "{}", replies[&3]);
    let message = replies[&3]["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("may still run"), "{}", replies[&3]);
    assert_eq!(replies[&4]["result"], json!({}));
    let served = released(&acp.endpoint, acp.server).await?;
    assert_eq!(
        served
            .iter()
            .filter(|line| *line == "GET /api/event")
            .count(),
        4
    );
    Ok(())
}

#[tokio::test]
async fn fork_failures_roll_back_only_the_child_and_release_its_claim() -> TestResult {
    let root = Scratch::new("acp-fork-rollback")?;
    let cwd = root.path().to_string_lossy().replace('\\', "/");
    for failure in ["placement", "window", "mcp", "replay"] {
        let mut scripts = session_scripts(&cwd);
        scripts.pop();
        let parent = json!({"data":{"id":"ses_parent","location":{"directory":cwd}}});
        let actual = if failure == "placement" {
            format!("{cwd}/other")
        } else {
            cwd.clone()
        };
        let child = json!({"data":{"id":"ses_child","parentID":"ses_parent","projectID":"prj_acp",
            "cost":0.0,"tokens":{"input":0.0,"output":0.0,"reasoning":0.0,"cache":{"read":0.0,"write":0.0}},
            "time":{"created":1.0,"updated":1.0},"title":"child","location":{"directory":actual},"agent":"build"}});
        scripts.extend([
            Script::json("GET", "/api/session/ses_parent", 200, &parent.to_string()),
            Script::json(
                "POST",
                "/api/session/ses_parent/fork",
                200,
                &child.to_string(),
            ),
        ]);
        if failure == "window" {
            scripts.push(Script::status("GET", "/api/event?session=ses_child", 503));
        }
        if matches!(failure, "mcp" | "replay") {
            scripts.push(Script::status(
                "PUT",
                format!(
                    "/api/mcp/tools?location%5Bdirectory%5D={}",
                    encode_query_component(&cwd)
                ),
                if failure == "mcp" { 500 } else { 204 },
            ));
        }
        if failure == "replay" {
            scripts.push(Script::json(
                "GET",
                "/api/session/ses_child/message?order=asc&limit=200",
                200,
                "{}",
            ));
        }
        scripts.push(
            Script::status("DELETE", "/api/session/ses_child?if_unmodified=1", 204)
                .require_windows_closed(),
        );
        let mut acp = connect(scripts).await?;
        let reply = acp
            .call(
                2,
                "session/fork",
                json!({"cwd":cwd,"sessionId":"ses_parent",
            "mcpServers":[{"name":"tools","command":"runner","args":[],"env":[]}]}),
            )
            .await?;
        let message = reply["error"]["message"]
            .as_str()
            .ok_or("expected fork failure")?;
        if failure == "replay" {
            assert!(message.contains("replay"), "{reply}");
        }
        let prompted = acp
            .call(
                3,
                "session/prompt",
                json!({"sessionId":"ses_child","prompt":[{"type":"text","text":"hello"}]}),
            )
            .await?;
        assert!(
            prompted["error"]["message"]
                .as_str()
                .is_some_and(|s| s.contains("not attached")),
            "{prompted}"
        );
        released(&acp.endpoint, acp.server).await?;
    }
    Ok(())
}
