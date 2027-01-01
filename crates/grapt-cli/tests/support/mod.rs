use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::sync::Notify;

use super::TestResult;

#[derive(Debug)]
pub(super) struct Script {
    method: String,
    path: String,
    status: u16,
    content_type: &'static str,
    body: String,
    expected_json: Option<serde_json::Value>,
    open_sse_chunks: Option<Vec<String>>,
    deferred_sse: Option<(std::sync::Arc<tokio::sync::Notify>, String)>,
    held_response: Option<(Arc<Notify>, Arc<Notify>)>,
    response_sent: Option<std::sync::Arc<tokio::sync::Notify>>,
    require_live_sse: bool,
    required_header: Option<String>,
    require_windows_closed: bool,
    lose_response: bool,
    cut_short: bool,
    optional: bool,
}

impl Script {
    pub(super) fn status(method: impl Into<String>, path: impl Into<String>, status: u16) -> Self {
        Self {
            content_type: "text/plain",
            ..Self::json(method, path, status, "")
        }
    }

    pub(super) fn json(
        method: impl Into<String>,
        path: impl Into<String>,
        status: u16,
        body: &str,
    ) -> Self {
        Self {
            method: method.into(),
            path: path.into(),
            status,
            content_type: "application/json",
            body: body.to_owned(),
            expected_json: None,
            open_sse_chunks: None,
            deferred_sse: None,
            held_response: None,
            response_sent: None,
            require_live_sse: false,
            required_header: None,
            require_windows_closed: false,
            lose_response: false,
            cut_short: false,
            optional: false,
        }
    }

    pub(super) fn sse(method: impl Into<String>, path: impl Into<String>, body: &str) -> Self {
        Self {
            content_type: "text/event-stream",
            ..Self::json(method, path, 200, body)
        }
    }

    /// Separate HTTP chunks followed by an open stream: a pending-frame
    /// overflow cannot borrow EOF as its recovery trigger.
    pub(super) fn sse_chunks_open(path: impl Into<String>, chunks: Vec<String>) -> Self {
        let mut script = Self::sse("GET", path, "");
        script.open_sse_chunks = Some(chunks);
        script
    }

    /// Release one bounded flood only after the host observes the valid prefix.
    pub(super) fn defer_sse(
        mut self,
        signal: std::sync::Arc<tokio::sync::Notify>,
        body: String,
    ) -> Self {
        self.deferred_sse = Some((signal, body));
        self
    }

    pub(super) fn signal_response(mut self, signal: std::sync::Arc<tokio::sync::Notify>) -> Self {
        self.response_sent = Some(signal);
        self
    }

    pub(super) fn hold_response(mut self, arrived: Arc<Notify>, release: Arc<Notify>) -> Self {
        self.held_response = Some((arrived, release));
        self
    }

    /// Require exactly this JSON body. A [`MINTED`] string matches the id the
    /// client chose for its input: the same one everywhere in one run.
    pub(super) fn expect_json(mut self, value: serde_json::Value) -> Self {
        self.expected_json = Some(value);
        self
    }

    /// Read the request, then close the connection without an answer: the
    /// service did what was asked, and the client never learns it.
    pub(super) fn lose_response(mut self) -> Self {
        self.lose_response = true;
        self
    }

    /// Answer with one byte less of the body than the head declares, then
    /// close the connection.
    pub(super) fn cut_short(mut self) -> Self {
        self.cut_short = true;
        self
    }

    /// Answer the request if the client sends it, without waiting for it:
    /// for a read a race may or may not issue.
    pub(super) fn optional(mut self) -> Self {
        self.optional = true;
        self
    }

    pub(super) fn require_live_sse(mut self) -> Self {
        self.require_live_sse = true;
        self
    }

    /// Answer only once every Session window the client opened has closed.
    pub(super) fn require_windows_closed(mut self) -> Self {
        self.require_windows_closed = true;
        self
    }

    /// Answer only a request whose headers carry `name: value`: the name in
    /// any case, the value exactly.
    pub(super) fn require_header(mut self, line: &str) -> Self {
        self.required_header = Some(line.to_owned());
        self
    }

    fn verify_request(&self, request: &str, minted: &mut Option<String>) -> TestResult {
        if let Some(header) = &self.required_header {
            check_required_header(request, &self.method, &self.path, header)?;
        }
        if let Some(expected) = &self.expected_json {
            let (_, body) = request
                .split_once("\r\n\r\n")
                .ok_or("request body delimiter absent")?;
            let actual: serde_json::Value = serde_json::from_str(body)?;
            if !json_matches(&actual, expected, minted) {
                return Err(format!(
                    "unexpected JSON body for {} {}: {actual}",
                    self.method, self.path
                )
                .into());
            }
        }
        Ok(())
    }
}

/// Stands for the input id the client minted, in an expected JSON body.
pub(super) const MINTED: &str = "$minted";

fn json_matches(
    actual: &serde_json::Value,
    expected: &serde_json::Value,
    minted: &mut Option<String>,
) -> bool {
    use serde_json::Value;
    match (actual, expected) {
        (Value::String(id), Value::String(placeholder)) if placeholder == MINTED => {
            id.starts_with("msg_") && minted.get_or_insert_with(|| id.clone()) == id
        }
        (Value::Object(actual), Value::Object(expected)) => {
            actual.len() == expected.len()
                && expected.iter().all(|(key, value)| {
                    actual
                        .get(key)
                        .is_some_and(|actual| json_matches(actual, value, minted))
                })
        }
        (Value::Array(actual), Value::Array(expected)) => {
            actual.len() == expected.len()
                && actual
                    .iter()
                    .zip(expected)
                    .all(|(actual, expected)| json_matches(actual, expected, minted))
        }
        _ => actual == expected,
    }
}

pub(super) async fn spawn_server(
    scripts: Vec<Script>,
) -> TestResult<(String, tokio::task::JoinHandle<TestResult<Vec<String>>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let mut remaining = scripts;
        let mut requests = Vec::new();
        let mut held_responses = tokio::task::JoinSet::new();
        let mut held_streams: Vec<tokio::net::TcpStream> = Vec::new();
        // Session windows are held as the service holds them, unscripted.
        let mut windows: Vec<tokio::net::TcpStream> = Vec::new();
        // Floods, each released in turn.
        let mut deferred: std::collections::VecDeque<(usize, Arc<Notify>, String)> =
            std::collections::VecDeque::new();
        let mut minted = None;
        while remaining.iter().any(|script| !script.optional) {
            let mut stream = loop {
                let Some((index, signal, body)) = deferred.front() else {
                    break listener.accept().await?.0;
                };
                tokio::select! {
                    accepted = listener.accept() => break accepted?.0,
                    () = signal.notified() => {
                        held_streams[*index].write_all(
                            format!("{:x}\r\n{}\r\n", body.len(), body).as_bytes()
                        ).await?;
                        deferred.pop_front();
                    }
                }
            };
            let request = read_request(&mut stream).await?;
            let Some((method, path)) = request_line(&request)? else {
                continue;
            };
            let path = normalize_event_path(&request, method, path);
            let position = remaining
                .iter()
                .position(|script| method == script.method && path == script.path);
            let Some(position) = position else {
                if method != "GET" || !path.starts_with("/api/event?session=") {
                    return Err(format!("no scripted response for {method} {path}").into());
                }
                open_window(&mut stream).await?;
                requests.push(format!("{method} {path}"));
                windows.push(stream);
                continue;
            };
            let mut script = remaining.remove(position);
            check_script_preconditions(&script, method, path, &windows, &held_streams).await?;
            script.verify_request(&request, &mut minted)?;
            if let Some(id) = &minted {
                script.body = script.body.replace(MINTED, id);
            }
            requests.push(format!("{method} {path}"));
            if let Some((arrived, release)) = script.held_response.take() {
                let mut released = Box::pin(release.notified_owned());
                released.as_mut().enable();
                arrived.notify_one();
                held_responses.spawn(async move {
                    released.await;
                    if script.lose_response {
                        return Ok(stream.shutdown().await?);
                    }
                    write_response(&mut stream, &script).await
                });
                continue;
            }
            if script.lose_response {
                stream.shutdown().await?;
                drop(stream);
                if let Some(signal) = script.response_sent {
                    signal.notify_one();
                }
                continue;
            }
            write_response(&mut stream, &script).await?;
            if let Some(signal) = script.response_sent {
                signal.notify_one();
            }
            if script.open_sse_chunks.is_some() {
                if let Some((signal, body)) = script.deferred_sse {
                    deferred.push_back((held_streams.len(), signal, body));
                }
                held_streams.push(stream);
            }
        }
        drop(held_streams);
        tokio::spawn(hold_windows(windows));
        while let Some(response) = held_responses.join_next().await {
            response??;
        }
        Ok(requests)
    });
    Ok((format!("http://{address}"), server))
}

fn normalize_event_path<'a>(request: &str, method: &str, path: &'a str) -> &'a str {
    // Prompt scripts describe the approver feed. It must now carry the same
    // window identity as its approver header. Idle windows still use the
    // explicit query path and never consume that feed.
    match path.strip_prefix("/api/event?session=") {
        Some(id)
            if check_required_header(request, method, path, &format!("x-grapt-approver: {id}"))
                .is_ok() =>
        {
            "/api/event"
        }
        _ => path,
    }
}

async fn check_script_preconditions(
    script: &Script,
    method: &str,
    path: &str,
    windows: &[tokio::net::TcpStream],
    held_streams: &[tokio::net::TcpStream],
) -> TestResult {
    if script.require_live_sse {
        let approver = held_streams.first().ok_or("approver stream absent")?;
        let mut byte = [0];
        if tokio::time::timeout(
            std::time::Duration::from_millis(50),
            approver.peek(&mut byte),
        )
        .await
        .is_ok()
        {
            return Err("approver stream closed before later permission".into());
        }
    }
    if script.require_windows_closed
        && (!windows_closed(windows).await || !windows_closed(held_streams).await)
    {
        return Err(format!("{method} {path} found a Session window still held").into());
    }
    Ok(())
}

fn check_required_header(request: &str, method: &str, path: &str, header: &str) -> TestResult {
    let (name, value) = header.split_once(": ").ok_or("header lacks a name")?;
    let head = request.split("\r\n\r\n").next().unwrap_or_default();
    let present = head.lines().skip(1).any(|line| {
        line.split_once(':')
            .is_some_and(|(key, actual)| key.eq_ignore_ascii_case(name) && actual.trim() == value)
    });
    if !present {
        return Err(format!("{method} {path} lacks {header}").into());
    }
    Ok(())
}

/// Keep serving windows after the scripts run out, as the service holds them
/// until their client lets go.
async fn hold_windows(windows: Vec<tokio::net::TcpStream>) {
    for mut window in windows {
        let mut discard = [0; 64];
        while window.read(&mut discard).await.is_ok_and(|read| read > 0) {}
    }
}

/// The method and path `request` names, or none for a connection closed
/// before it sent one, as an aborted window's is.
fn request_line(request: &str) -> TestResult<Option<(&str, &str)>> {
    if request.is_empty() {
        return Ok(None);
    }
    let first = request.lines().next().ok_or("request line absent")?;
    let mut words = first.split_whitespace();
    let method = words.next().ok_or("request method absent")?;
    let path = words.next().ok_or("request path absent")?;
    Ok(Some((method, path)))
}

/// Answer a Session window subscription as the service does and keep it open.
async fn open_window(stream: &mut tokio::net::TcpStream) -> TestResult {
    let connected = "event: message\r\ndata: {\"type\":\"server.connected\",\"id\":\"evt_window\",\"data\":{}}\r\n\r\n";
    let head =
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
    let chunk = format!("{head}{:x}\r\n{connected}\r\n", connected.len());
    stream.write_all(chunk.as_bytes()).await?;
    Ok(())
}

/// Whether the client closed every window, waiting briefly for each.
async fn windows_closed(windows: &[tokio::net::TcpStream]) -> bool {
    for window in windows {
        let mut byte = [0];
        let wait = std::time::Duration::from_secs(2);
        let peeked = tokio::time::timeout(wait, window.peek(&mut byte)).await;
        if !matches!(peeked, Ok(Ok(0) | Err(_))) {
            return false;
        }
    }
    true
}

pub(super) async fn spawn_retrying_catalog_server(
    cwd: &str,
) -> TestResult<(
    String,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<TestResult<Vec<String>>>,
)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (stop, mut stopped) = oneshot::channel();
    let encoded = encode_query_component(cwd);
    let query = format!("?location%5Bdirectory%5D={encoded}");
    let default_path = format!("/api/model/default{query}");
    let models_path = format!("/api/model{query}");
    let agents_path = format!("/api/agent{query}");
    let commands_path = format!("/api/command{query}");
    let skills_path = format!("/api/skill{query}");
    let session = format!(
        r#"{{"data":{{"id":"ses_retry","title":"ACP","location":{{"directory":"{cwd}"}},"agent":"build","model":{{"providerID":"vendor","id":"model","variant":"high"}}}}}}"#
    );
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        let mut windows = Vec::new();
        let mut default_attempts = 0usize;
        loop {
            let accepted = tokio::select! {
                _ = &mut stopped => break,
                accepted = listener.accept() => accepted,
            };
            let (mut stream, _) = accepted?;
            let request = read_request(&mut stream).await?;
            let Some((method, path)) = request_line(&request)? else {
                continue;
            };
            let script = if method == "GET" && path == default_path {
                default_attempts = default_attempts.saturating_add(1);
                if default_attempts == 1 {
                    Script::json("GET", path, 500, r#"{"error":"catalog composing"}"#)
                } else {
                    Script::json(
                        "GET",
                        path,
                        200,
                        r#"{"data":{"providerID":"vendor","id":"model","variant":"high"}}"#,
                    )
                }
            } else if method == "GET" && path == models_path {
                Script::json(
                    "GET",
                    path,
                    200,
                    r#"{"data":[{"providerID":"vendor","id":"model","name":"Model","enabled":true,"variants":[{"id":"high"}]}]}"#,
                )
            } else if method == "GET" && path == agents_path {
                Script::json(
                    "GET",
                    path,
                    200,
                    r#"{"data":[{"id":"build","name":"Build","mode":"primary","hidden":false}]}"#,
                )
            } else if method == "GET" && (path == commands_path || path == skills_path) {
                Script::json("GET", path, 200, r#"{"data":[]}"#)
            } else if method == "POST" && path == "/api/session" {
                Script::json("POST", path, 200, &session)
            } else if method == "GET" && path.starts_with("/api/event?session=") {
                open_window(&mut stream).await?;
                windows.push(stream);
                continue;
            } else {
                return Err(format!("unexpected retry fixture request: {method} {path}").into());
            };
            requests.push(format!("{method} {path}"));
            write_response(&mut stream, &script).await?;
        }
        Ok(requests)
    });
    Ok((format!("http://{address}"), stop, server))
}

fn encode_query_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

async fn write_response(stream: &mut tokio::net::TcpStream, script: &Script) -> TestResult {
    if let Some(chunks) = &script.open_sse_chunks {
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await?;
        for chunk in chunks {
            stream
                .write_all(format!("{:x}\r\n{}\r\n", chunk.len(), chunk).as_bytes())
                .await?;
        }
        return Ok(());
    }
    let reason = match script.status {
        200 => "OK",
        409 => "Conflict",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let response = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        script.status,
        script.content_type,
        script.body.len() + usize::from(script.cut_short),
        script.body
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

pub(super) async fn read_request(stream: &mut tokio::net::TcpStream) -> TestResult<String> {
    const MAX_REQUEST: usize = 65_536;
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4_096];
    loop {
        let amount = stream.read(&mut chunk).await?;
        if amount == 0 {
            break;
        }
        if bytes.len().saturating_add(amount) > MAX_REQUEST {
            return Err("request exceeded test server bound".into());
        }
        bytes.extend_from_slice(&chunk[..amount]);
        if let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = core::str::from_utf8(&bytes[..header_end + 4])?;
            let content_length = head
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length: ")
                        .or_else(|| line.strip_prefix("Content-Length: "))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if bytes.len() >= header_end + 4 + content_length {
                break;
            }
        }
    }
    Ok(String::from_utf8(bytes)?)
}
