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
    after.push(Script::status("POST", "/api/session/ses_1/interrupt", 204));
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
    let mut acp = start(&root, vec![refused]).await?;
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
    acp.created = acp
        .call(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await?;
    Ok(acp)
}
