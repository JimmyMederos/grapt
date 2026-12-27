use std::collections::VecDeque;
use std::io::{BufReader, Cursor, Write};
use std::sync::Arc;
use std::time::Duration;

use grapt_types::SessionId;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex};

use super::{
    parse_stdin_command, read_bounded_line, run_with_frames, PermissionDecision, StdinCommand,
    StdinFrame, ACTIVE_POLL_INTERVAL, TERMINAL_POLL_INTERVAL,
};
use crate::client::ClientEndpoint;
use crate::command::completions::Shell;
use crate::held_clock::HeldClock;
use crate::{
    ApiClient, AutoReply, BoundedOutput, CliCommand, CliLimitValues, CliLimits, CommandError,
    OutputError, OutputMode, PromptSource, RunError, Runner,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

type InterruptHook = Box<dyn Fn(&mut MockState) + Send>;
type PromptHook = Box<dyn Fn(&mut MockState, usize) + Send>;

struct MockState {
    active: bool,
    command_running: bool,
    provider_waiting: bool,
    messages: String,
    permissions: String,
    sse_queue: VecDeque<(bool, String)>,
    sse_live: Option<mpsc::UnboundedReceiver<String>>,
    prompt_responses: VecDeque<(u16, String)>,
    permission_reply_status: u16,
    permission_list_count: usize,
    permission_reply_count: usize,
    permission_hold: Option<Arc<tokio::sync::Notify>>,
    permission_held_count: usize,
    prompt_count: usize,
    interrupt_count: usize,
    hold_messages_after_seed: bool,
    hold_messages_on_inactive: bool,
    active_hold: Option<Arc<tokio::sync::Notify>>,
    active_held_count: usize,
    active_request_count: usize,
    messages_503_hold: bool,
    messages_503_remaining: usize,
    messages_503_retry_after: u64,
    messages_503_count: usize,
    active_polls_after_503: usize,
    complete_after_active_polls: Option<usize>,
    on_interrupt: Option<InterruptHook>,
    on_permission: Option<InterruptHook>,
    on_prompt: Option<PromptHook>,
    /// Told how long the client pauses after each reply it has read whole.
    pauses: Option<mpsc::UnboundedSender<Duration>>,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            active: false,
            command_running: false,
            provider_waiting: false,
            messages: r#"{"data":[],"cursor":{}}"#.to_owned(),
            permissions: r#"{"data":[],"hasMore":false}"#.to_owned(),
            sse_queue: VecDeque::new(),
            sse_live: None,
            prompt_responses: VecDeque::new(),
            permission_reply_status: 204,
            permission_list_count: 0,
            permission_reply_count: 0,
            permission_hold: None,
            permission_held_count: 0,
            prompt_count: 0,
            interrupt_count: 0,
            hold_messages_after_seed: false,
            hold_messages_on_inactive: false,
            active_hold: None,
            active_held_count: 0,
            active_request_count: 0,
            messages_503_hold: false,
            messages_503_remaining: 0,
            messages_503_retry_after: 1,
            messages_503_count: 0,
            active_polls_after_503: 0,
            complete_after_active_polls: None,
            on_interrupt: None,
            on_permission: None,
            on_prompt: None,
            pauses: None,
        }
    }
}

async fn spawn_mock(
    state: Arc<Mutex<MockState>>,
) -> TestResult<(String, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/", listener.local_addr()?);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(handle_mock_connection(stream, state));
        }
    });
    Ok((endpoint, task))
}

/// [`spawn_mock`] for a paused clock, which stands still during every exchange
/// and moves only by the pause the client takes between two of them.
async fn spawn_paced_mock(
    state: Arc<Mutex<MockState>>,
) -> TestResult<(String, tokio::task::JoinHandle<()>)> {
    let held = HeldClock::hold();
    let (pauses, mut taken) = mpsc::unbounded_channel();
    state.lock().await.pauses = Some(pauses);
    tokio::spawn(async move {
        let _held = held;
        while let Some(pause) = taken.recv().await {
            tokio::time::advance(pause).await;
        }
    });
    spawn_mock(state).await
}

/// How long the client pauses once it has this reply, if it does not go
/// straight on to its next request.
fn pause_after(
    state: &MockState,
    (method, path): (&str, &str),
    retry_after: Option<u64>,
) -> Option<Duration> {
    if let Some(seconds) = retry_after {
        return Some(Duration::from_secs(seconds));
    }
    match (method, path) {
        ("POST", "/api/session/ses_1/prompt") | ("GET", "/api/session/active") => {
            Some(ACTIVE_POLL_INTERVAL)
        }
        ("GET", "/api/session/ses_1/permission") if !state.active => Some(TERMINAL_POLL_INTERVAL),
        _ => None,
    }
}

async fn handle_mock_connection(mut stream: TcpStream, state: Arc<Mutex<MockState>>) {
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            }
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let content_len = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while raw.len() < header_end + content_len {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
        }
    }
    let first = head.lines().next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts
        .next()
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default();
    if method == "GET" && path == "/api/event" {
        serve_mock_sse(&mut stream, &state).await;
        return;
    }
    let (status, retry_after, body) = mock_api_reply(&state, method, path).await;
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        409 => "Conflict",
        503 => "Service Unavailable",
        _ => "Not Found",
    };
    let retry_header = retry_after
        .map(|seconds| format!("Retry-After: {seconds}\r\n"))
        .unwrap_or_default();
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{retry_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let paced = {
        let state = state.lock().await;
        state
            .pauses
            .clone()
            .zip(pause_after(&state, (method, path), retry_after))
    };
    if let Some((pauses, pause)) = paced {
        // The client drops its socket once it has the whole reply. By the time
        // that shows here it has run on to its pause, on this same thread.
        let _ = stream.shutdown().await;
        let _ = stream.read(&mut chunk).await;
        let _ = pauses.send(pause);
    }
}

async fn serve_mock_sse(stream: &mut TcpStream, state: &Mutex<MockState>) {
    let ((keep_open, body), live) = {
        let mut guard = state.lock().await;
        (
            guard.sse_queue.pop_front().unwrap_or((true, String::new())),
            guard.sse_live.take(),
        )
    };
    if keep_open {
        let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
        if stream.write_all(header.as_bytes()).await.is_err() {
            return;
        }
        if !body.is_empty() {
            let framed = format!("{:x}\r\n{body}\r\n", body.len());
            if stream.write_all(framed.as_bytes()).await.is_err() {
                return;
            }
        }
        if let Some(mut live) = live {
            while let Some(frame) = live.recv().await {
                let framed = format!("{:x}\r\n{frame}\r\n", frame.len());
                if stream.write_all(framed.as_bytes()).await.is_err() {
                    return;
                }
            }
        }
        let mut sink = [0_u8; 16];
        let _ = stream.read(&mut sink).await;
    } else {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    }
}

async fn wait_hold<'a>(
    state: &'a Mutex<MockState>,
    mut guard: tokio::sync::MutexGuard<'a, MockState>,
    pick: impl FnOnce(&mut MockState) -> Option<Arc<tokio::sync::Notify>>,
) -> tokio::sync::MutexGuard<'a, MockState> {
    if let Some(hold) = pick(&mut guard) {
        let waiter = hold.notified();
        tokio::pin!(waiter);
        waiter.as_mut().enable();
        drop(guard);
        waiter.await;
        return state.lock().await;
    }
    guard
}

async fn mock_permission_reply<'a>(
    state: &'a Mutex<MockState>,
    guard: tokio::sync::MutexGuard<'a, MockState>,
) -> (u16, Option<u64>, String) {
    let mut guard = wait_hold(state, guard, |s| {
        s.permission_hold
            .clone()
            .inspect(|_| s.permission_held_count += 1)
    })
    .await;
    guard.permission_reply_count += 1;
    if let Some(cb) = guard.on_permission.take() {
        cb(&mut guard);
        guard.on_permission = Some(cb);
    }
    let settled = r#"{"_tag":"PermissionNotLiveError","requestID":"per_1","reason":"shutdown","message":"Permission request already settled: per_1"}"#;
    let status = guard.permission_reply_status;
    (
        status,
        None,
        if status == 409 { settled } else { "" }.to_owned(),
    )
}

async fn mock_api_reply(
    state: &Mutex<MockState>,
    method: &str,
    path: &str,
) -> (u16, Option<u64>, String) {
    let mut guard = state.lock().await;
    match (method, path) {
        ("GET", "/api/session/active") => {
            guard.active_request_count += 1;
            guard = wait_hold(state, guard, |s| {
                s.active_hold.clone().inspect(|_| s.active_held_count += 1)
            })
            .await;
            if guard.active && !guard.messages_503_hold && guard.messages_503_remaining == 0 {
                if let Some(limit) = guard.complete_after_active_polls {
                    guard.active_polls_after_503 += 1;
                    if guard.active_polls_after_503 >= limit {
                        guard.active = false;
                        guard.messages = page(&[
                            assistant_row("msg_a1", "done-after-busy", None),
                            user_row("msg_u1", "durable"),
                        ]);
                    }
                }
            }
            if !guard.active && guard.hold_messages_on_inactive {
                guard.hold_messages_on_inactive = false;
                guard.messages_503_hold = true;
            }
            let body = if guard.active {
                serde_json::json!({"data":{"ses_1":{"type":"running",
                    "commandRunning":guard.command_running, "providerWaiting":guard.provider_waiting}}}).to_string()
            } else {
                r#"{"data":{}}"#.to_owned()
            };
            (200, None, body)
        }
        ("GET", "/api/session/ses_1/message") => {
            if guard.messages_503_hold || guard.messages_503_remaining > 0 {
                if guard.messages_503_remaining > 0 {
                    guard.messages_503_remaining -= 1;
                }
                guard.messages_503_count += 1;
                (
                    503,
                    Some(guard.messages_503_retry_after),
                    r#"{"_tag":"ServiceUnavailableError","service":"history-read"}"#.to_owned(),
                )
            } else {
                if guard.hold_messages_after_seed {
                    guard.hold_messages_after_seed = false;
                    guard.messages_503_hold = true;
                }
                (200, None, guard.messages.clone())
            }
        }
        ("GET", "/api/session/ses_1/permission") => {
            guard.permission_list_count += 1;
            (200, None, guard.permissions.clone())
        }
        ("POST", "/api/session/ses_1/prompt") => {
            guard.prompt_count += 1;
            let count = guard.prompt_count;
            if let Some(cb) = guard.on_prompt.take() {
                cb(&mut guard, count);
                guard.on_prompt = Some(cb);
            }
            let (status, body) = guard.prompt_responses.pop_front().unwrap_or_else(|| {
                (
                    200,
                    format!(
                        r#"{{"data":{{"type":"user","admittedSeq":{count},"id":"msg_u{count}","sessionID":"ses_1","timeCreated":1.0,"data":{{"text":"hi"}},"delivery":"queue"}}}}"#
                    ),
                )
            });
            (status, None, body)
        }
        ("POST", "/api/session/ses_1/interrupt") => {
            guard.interrupt_count += 1;
            if let Some(cb) = guard.on_interrupt.take() {
                cb(&mut guard);
                guard.on_interrupt = Some(cb);
            }
            (200, None, String::new())
        }
        ("POST", p) if p.starts_with("/api/session/ses_1/permission/") => {
            mock_permission_reply(state, guard).await
        }
        _ => (404, None, String::new()),
    }
}

fn mock_runner(endpoint: &str, limits: CliLimits) -> TestResult<Runner> {
    let client = ApiClient::loopback_within(
        ClientEndpoint::attributed_loopback(endpoint)?,
        None,
        limits,
        Duration::from_secs(5),
        Duration::from_secs(5),
    )?;
    Ok(Runner::new(client))
}

fn parse_ndjson(bytes: &[u8]) -> TestResult<Vec<Value>> {
    String::from_utf8(bytes.to_vec())?
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).map_err(Into::into))
        .collect()
}

fn page(rows: &[String]) -> String {
    format!(r#"{{"data":[{}],"cursor":{{}}}}"#, rows.join(","))
}

fn user_row(id: &str, text: &str) -> String {
    format!(r#"{{"type":"user","id":"{id}","time":{{"created":1.0}},"text":"{text}"}}"#)
}

fn assistant_row(id: &str, text: &str, error: Option<(&str, &str)>) -> String {
    match error {
        Some((kind, message)) => format!(
            r#"{{"type":"assistant","id":"{id}","time":{{"created":2.0,"completed":3.0}},"agent":"code","model":{{"providerID":"openai","id":"gpt-5"}},"content":[{{"type":"text","text":"{text}"}}],"error":{{"type":"{kind}","message":"{message}"}}}}"#
        ),
        None => format!(
            r#"{{"type":"assistant","id":"{id}","time":{{"created":2.0,"completed":3.0}},"agent":"code","model":{{"providerID":"openai","id":"gpt-5"}},"content":[{{"type":"text","text":"{text}"}}],"finish":"stop"}}"#
        ),
    }
}

fn pending_permission_page(with_policy: bool) -> String {
    let meta = if with_policy {
        r#","metadata":{"policy":{"ownerFloor":false,"removesFiles":false}}"#
    } else {
        ""
    };
    format!(
        r#"{{"data":[{{"id":"per_1","sessionID":"ses_1","action":"fs.modify","resources":["a.txt"],"status":"pending","source":{{"type":"tool","messageID":"msg_a1","callID":"call_1"}}{meta}}}],"hasMore":false}}"#
    )
}

#[test]
fn oversized_line_drains_without_losing_next_frame() {
    let mut raw = vec![b'x'; 128];
    raw.push(b'\n');
    raw.extend_from_slice(b"{\"type\":\"close\",\"id\":\"c1\"}\r\n");
    let mut reader = BufReader::with_capacity(16, Cursor::new(raw));
    assert_eq!(
        read_bounded_line(&mut reader, 32),
        Some(StdinFrame::Oversized { max_bytes: 32 })
    );
    assert_eq!(
        read_bounded_line(&mut reader, 32),
        Some(StdinFrame::Line(
            b"{\"type\":\"close\",\"id\":\"c1\"}".to_vec()
        ))
    );
    assert_eq!(read_bounded_line(&mut reader, 32), None);
}

#[test]
fn unbounded_no_newline_stream_drains_to_eof_without_oom() {
    let mut reader = BufReader::with_capacity(16, Cursor::new(vec![b'a'; 1024]));
    assert_eq!(
        read_bounded_line(&mut reader, 64),
        Some(StdinFrame::Oversized { max_bytes: 64 })
    );
    assert_eq!(read_bounded_line(&mut reader, 64), None);
}

#[test]
fn protocol_parsing_accepts_all_commands_and_rejects_unknown_fields() {
    assert_eq!(parse_stdin_command(b"   \t  "), Ok(None));
    assert_eq!(
        parse_stdin_command(br#"{"type":"prompt","id":"p1","text":"hello"}"#),
        Ok(Some(StdinCommand::Prompt {
            id: Some("p1".to_owned()),
            text: "hello".to_owned(),
        }))
    );
    assert_eq!(
        parse_stdin_command(br#"{"type":"interrupt"}"#),
        Ok(Some(StdinCommand::Interrupt { id: None }))
    );
    for (raw, expected) in [
        ("once", PermissionDecision::Once),
        ("session", PermissionDecision::Session),
        ("always", PermissionDecision::Always),
        ("reject", PermissionDecision::Reject),
    ] {
        let frame =
            format!(r#"{{"type":"permission","id":"k1","request_id":"per_1","decision":"{raw}"}}"#);
        assert_eq!(
            parse_stdin_command(frame.as_bytes()),
            Ok(Some(StdinCommand::Permission {
                id: Some("k1".to_owned()),
                request_id: "per_1".to_owned(),
                decision: expected,
                message: None,
            }))
        );
    }
    assert_eq!(
        parse_stdin_command(br#"{"type":"close","id":"c1"}"#),
        Ok(Some(StdinCommand::Close {
            id: Some("c1".to_owned()),
        }))
    );

    let bad_json = parse_stdin_command(b"{broken");
    assert!(matches!(
        bad_json,
        Err(error) if error.code == "invalid_json" && error.id.is_none()
    ));
    let unknown_field = parse_stdin_command(br#"{"type":"close","id":"x1","unexpected":true}"#);
    assert!(matches!(
        unknown_field,
        Err(error) if error.code == "invalid_command" && error.id.as_deref() == Some("x1")
    ));
    let unknown_type = parse_stdin_command(br#"{"type":"bogus","id":"x2"}"#);
    assert!(matches!(
        unknown_type,
        Err(error) if error.code == "invalid_command" && error.id.as_deref() == Some("x2")
    ));
}

#[test]
fn cli_flag_validation_and_completions_cover_bidi_stdio() -> Result<(), CommandError> {
    let parsed = CliCommand::parse([
        "run",
        "--bidi-stdio",
        "--jsonl",
        "--new",
        "--mode",
        "plan",
        "--inspect",
        "--auto",
    ])?;
    assert!(matches!(
        parsed,
        CliCommand::Run {
            prompt: PromptSource::BidiStdio,
            output: OutputMode::Jsonl,
            ..
        }
    ));
    for invalid in [
        vec!["run", "--bidi-stdio"],
        vec!["run", "--bidi-stdio", "--json"],
        vec!["run", "--bidi-stdio", "--jsonl", ""],
        vec!["run", "--bidi-stdio", "--jsonl", "   "],
        vec!["run", "--bidi-stdio", "--jsonl", "positional"],
        vec!["run", "--bidi-stdio", "--jsonl", "--prompt", "hi"],
        vec!["run", "--bidi-stdio", "--jsonl", "--stdin"],
        vec!["run", "--bidi-stdio", "--jsonl", "--background"],
        vec!["run", "--bidi-stdio", "--jsonl", "--resident"],
        vec!["run", "--bidi-stdio", "--jsonl", "--ephemeral"],
        vec!["run", "--bidi-stdio", "--jsonl", "--output-schema", "{}"],
        vec!["run", "--bidi-stdio", "--jsonl", "--max-steps", "2"],
        vec!["run", "--bidi-stdio", "--jsonl", "--max-budget-usd", "1.0"],
        vec!["run", "--bidi-stdio", "--jsonl", "--input-id", "msg_1"],
    ] {
        assert!(CliCommand::parse(invalid.clone()).is_err(), "{invalid:?}");
    }
    for shell in [Shell::Bash, Shell::Zsh, Shell::Fish, Shell::PowerShell] {
        let script = shell.script();
        assert!(
            script.contains("bidi-stdio"),
            "{shell:?} missing --bidi-stdio completion"
        );
    }
    Ok(())
}

#[tokio::test]
async fn oversized_stdin_line_over_real_pipe_recovers_for_next_frame() -> TestResult {
    let state = Arc::new(Mutex::new(MockState::default()));
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (reader, mut writer) = std::io::pipe()?;
    let (tx, rx) = mpsc::channel(8);
    let feeder = std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        while let Some(frame) = read_bounded_line(&mut reader, 64) {
            if tx.blocking_send(frame).is_err() {
                break;
            }
        }
    });
    let writer_thread = std::thread::spawn(move || -> std::io::Result<()> {
        let mut oversized = vec![b'z'; 256];
        oversized.push(b'\n');
        writer.write_all(&oversized)?;
        writer.write_all(b"{\"type\":\"close\",\"id\":\"c1\"}\n")?;
        writer.flush()
    });
    let runner = mock_runner(&endpoint, CliLimits::production())?;
    let mut out = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    let session: SessionId = "ses_1".parse()?;
    run_with_frames(&runner, session, rx, &mut out).await?;
    writer_thread
        .join()
        .map_err(|_| "writer thread panicked")??;
    feeder.join().map_err(|_| "feeder thread panicked")?;
    server.abort();
    let frames = parse_ndjson(&out.into_parts().0)?;
    assert!(frames
        .iter()
        .any(|f| f["type"] == "error" && f["code"] == "line_too_large"));
    assert!(frames
        .iter()
        .any(|f| f["type"] == "ack" && f["id"] == "c1" && f["command"] == "close"));
    Ok(())
}

#[tokio::test]
async fn concurrent_prompt_returns_turn_active_without_clobbering_active_turn() -> TestResult {
    let state = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state.lock().await;
        // Send a stale interrupted event on the SSE stream while Turn 1 is active;
        // it must not leak into Turn 1's completion status.
        guard.sse_queue.push_back((
            true,
            "event: message\ndata: {\"type\":\"session.execution.interrupted\",\"id\":\"evt_stale\",\"version\":1,\"sessionID\":\"ses_1\",\"seq\":1,\"data\":{}}\n\n".to_owned(),
        ));
        guard.on_prompt = Some(Box::new(|s, _| {
            s.active = true;
            s.messages = page(&[
                assistant_row("msg_a1", "first answer", None),
                user_row("msg_u1", "first"),
            ]);
        }));
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    let state_finish = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p1","text":"first"}"#.to_vec(),
        ))
        .await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p2","text":"second"}"#.to_vec(),
        ))
        .await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        state_finish.lock().await.active = false;
        tokio::time::sleep(Duration::from_millis(300)).await;
        tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
            .await?;
        TestResult::Ok(())
    });
    let runner = mock_runner(&endpoint, CliLimits::production())?;
    let mut out = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    run_with_frames(&runner, "ses_1".parse()?, rx, &mut out).await?;
    driver.await??;
    server.abort();
    assert_eq!(state.lock().await.prompt_count, 1);
    let frames = parse_ndjson(&out.into_parts().0)?;
    assert!(frames
        .iter()
        .any(|f| f["type"] == "error" && f["id"] == "p2" && f["code"] == "turn_active"));
    let completes: Vec<_> = frames
        .iter()
        .filter(|f| f["type"] == "turn_complete")
        .collect();
    assert_eq!(
        completes.len(),
        1,
        "expected strict 1:1 turn_complete: {frames:?}"
    );
    assert_eq!(completes[0]["status"], "completed");
    Ok(())
}

#[tokio::test]
async fn eof_and_close_with_pending_permission_interrupt_and_settle_cleanly() -> TestResult {
    for use_close in [false, true] {
        let state = Arc::new(Mutex::new(MockState::default()));
        {
            let mut guard = state.lock().await;
            guard.on_prompt = Some(Box::new(|s, _| {
                s.active = true;
                s.messages = page(&[user_row("msg_u1", "write file")]);
                s.permissions = pending_permission_page(false);
            }));
            guard.on_interrupt = Some(Box::new(|s| {
                s.active = false;
                s.permissions = r#"{"data":[],"hasMore":false}"#.to_owned();
                s.messages = page(&[
                    assistant_row("msg_a1", "", Some(("aborted", "Step interrupted"))),
                    user_row("msg_u1", "write file"),
                ]);
            }));
        }
        let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
        let (tx, rx) = mpsc::channel(8);
        let driver = tokio::spawn(async move {
            tx.send(StdinFrame::Line(
                br#"{"type":"prompt","id":"p1","text":"write file"}"#.to_vec(),
            ))
            .await?;
            tokio::time::sleep(Duration::from_millis(250)).await;
            if use_close {
                tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
                    .await?;
            }
            drop(tx);
            TestResult::Ok(())
        });
        let runner = mock_runner(&endpoint, CliLimits::production())?;
        let mut out = BoundedOutput::new(
            Vec::new(),
            Vec::new(),
            OutputMode::Jsonl,
            CliLimits::production(),
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            run_with_frames(&runner, "ses_1".parse()?, rx, &mut out),
        )
        .await??;
        driver.await??;
        server.abort();
        assert_eq!(
            state.lock().await.interrupt_count,
            1,
            "use_close={use_close} must interrupt pending turn"
        );
        let frames = parse_ndjson(&out.into_parts().0)?;
        assert!(
            frames
                .iter()
                .any(|f| f["type"] == "turn_complete" && f["status"] == "interrupted"),
            "use_close={use_close} frames={frames:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn durable_aborted_fallback_classifies_as_interrupted_without_sse_hint() -> TestResult {
    let state = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state.lock().await;
        guard.on_prompt = Some(Box::new(|s, _| {
            s.active = false;
            s.messages = page(&[
                assistant_row("msg_a1", "partial", Some(("aborted", "Step interrupted"))),
                user_row("msg_u1", "externally interrupted"),
            ]);
        }));
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    tx.send(StdinFrame::Line(
        br#"{"type":"prompt","id":"p1","text":"externally interrupted"}"#.to_vec(),
    ))
    .await?;
    tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
        .await?;
    drop(tx);
    let runner = mock_runner(&endpoint, CliLimits::production())?;
    let mut out = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    run_with_frames(&runner, "ses_1".parse()?, rx, &mut out).await?;
    server.abort();
    let frames = parse_ndjson(&out.into_parts().0)?;
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "turn_complete" && f["status"] == "interrupted"),
        "expected interrupted from durable aborted row: {frames:?}"
    );
    Ok(())
}

/// A refusal that carries its reason is still only a refusal of that prompt.
#[tokio::test]
async fn a_prompt_refused_with_a_body_leaves_the_session_open() -> TestResult {
    let state = Arc::new(Mutex::new(MockState::default()));
    let busy = r#"{"_tag":"ServiceUnavailableError","service":"session-create"}"#;
    (state.lock().await.prompt_responses).push_back((503, busy.to_owned()));
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    for line in [
        r#"{"type":"prompt","id":"p1","text":"hi"}"#,
        r#"{"type":"close","id":"c1"}"#,
    ] {
        tx.send(StdinFrame::Line(line.into())).await?;
    }
    drop(tx);
    let limits = CliLimits::production();
    let runner = mock_runner(&endpoint, limits)?;
    let mut out = BoundedOutput::new(Vec::new(), Vec::new(), OutputMode::Jsonl, limits);
    run_with_frames(&runner, "ses_1".parse()?, rx, &mut out).await?;
    server.abort();
    let frames = parse_ndjson(&out.into_parts().0)?;
    assert!(
        frames.iter().any(|f| f["code"] == "prompt_rejected"),
        "{frames:?}"
    );
    Ok(())
}

#[tokio::test]
async fn queued_and_unseen_admissions_never_fabricate_completed() -> TestResult {
    // Case 1: POST /prompt returns queued + durable notRunYet notice.
    let state = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state.lock().await;
        guard.prompt_responses.push_back((
            200,
            r#"{"data":{"type":"user","admittedSeq":1,"id":"msg_q1","sessionID":"ses_1","timeCreated":1.0,"data":{"text":"queued"},"delivery":"queue"},"queued":{"reason":"provider not connected"}}"#.to_owned(),
        ));
        guard.on_prompt = Some(Box::new(|s, _| {
            s.active = false;
            s.messages = r#"{"data":[{"type":"system","id":"msg_notice","metadata":{"notRunYet":true,"messageID":"msg_q1"},"time":{"created":1.5},"text":"Not run yet: provider not connected."}],"cursor":{}}"#.to_owned();
        }));
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    tx.send(StdinFrame::Line(
        br#"{"type":"prompt","id":"p1","text":"queued"}"#.to_vec(),
    ))
    .await?;
    tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
        .await?;
    drop(tx);
    let runner = mock_runner(&endpoint, CliLimits::production())?;
    let mut out = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    run_with_frames(&runner, "ses_1".parse()?, rx, &mut out).await?;
    server.abort();
    let frames = parse_ndjson(&out.into_parts().0)?;
    assert!(
        frames.iter().any(|f| {
            f["type"] == "ack"
                && f["id"] == "p1"
                && f["queued"] == true
                && f["reason"] == "provider not connected"
        }),
        "queued admission must emit queued ack: {frames:?}"
    );
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "error" && f["code"] == "not_run_yet"),
        "still-queued settlement must emit not_run_yet error: {frames:?}"
    );
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "turn_complete" && f["status"] == "failed"),
        "still-queued settlement must not fabricate completed: {frames:?}"
    );

    // Case 2: Unseen admission at settlement -> admission_unseen + failed.
    let state2 = Arc::new(Mutex::new(MockState::default()));
    let (endpoint2, server2) = spawn_mock(Arc::clone(&state2)).await?;
    let (tx2, rx2) = mpsc::channel(8);
    tx2.send(StdinFrame::Line(
        br#"{"type":"prompt","id":"p2","text":"vanished"}"#.to_vec(),
    ))
    .await?;
    tx2.send(StdinFrame::Line(br#"{"type":"close","id":"c2"}"#.to_vec()))
        .await?;
    drop(tx2);
    let runner2 = mock_runner(&endpoint2, CliLimits::production())?;
    let mut out2 = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    run_with_frames(&runner2, "ses_1".parse()?, rx2, &mut out2).await?;
    server2.abort();
    let frames2 = parse_ndjson(&out2.into_parts().0)?;
    assert!(
        frames2
            .iter()
            .any(|f| f["type"] == "error" && f["code"] == "admission_unseen"),
        "unseen admission must emit admission_unseen error: {frames2:?}"
    );
    assert!(
        frames2
            .iter()
            .any(|f| f["type"] == "turn_complete" && f["status"] == "failed"),
        "unseen admission must not fabricate completed: {frames2:?}"
    );
    Ok(())
}

#[tokio::test]
async fn small_cli_limits_reset_per_turn_and_overflow_emits_error_and_interrupts() -> TestResult {
    let mut values = CliLimits::production().values();
    values.stdout_bytes = 900;
    values.stdout_records = 6;
    let small_limits = CliLimits::try_new(CliLimitValues { ..values })?;

    // Part A: 3 consecutive turns exceed 900 total bytes across turns, but stay under per-turn cap.
    let state = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state.lock().await;
        guard.on_prompt = Some(Box::new(|s, n| {
            s.active = false;
            s.messages = page(&[
                assistant_row(&format!("msg_a{n}"), &"x".repeat(120), None),
                user_row(&format!("msg_u{n}"), "turn"),
            ]);
        }));
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(16);
    let driver = tokio::spawn(async move {
        for i in 1..=3 {
            let line = format!(r#"{{"type":"prompt","id":"p{i}","text":"turn {i}"}}"#);
            tx.send(StdinFrame::Line(line.into_bytes())).await?;
            tokio::time::sleep(Duration::from_millis(260)).await;
        }
        tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
            .await?;
        TestResult::Ok(())
    });
    let runner = mock_runner(&endpoint, small_limits)?;
    let mut out = BoundedOutput::new(Vec::new(), Vec::new(), OutputMode::Jsonl, small_limits);
    run_with_frames(&runner, "ses_1".parse()?, rx, &mut out).await?;
    driver.await??;
    server.abort();
    let (stdout, _, receipt) = out.into_parts();
    assert!(
        receipt.stdout_bytes > 900,
        "multi-turn total ({}) should surpass per-turn 900-byte cap",
        receipt.stdout_bytes
    );
    let frames = parse_ndjson(&stdout)?;
    assert_eq!(
        frames
            .iter()
            .filter(|f| f["type"] == "turn_complete")
            .count(),
        3
    );

    // Part B: Single turn overflows stdout_bytes while active -> emits typed error frame AND interrupts!
    let state2 = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state2.lock().await;
        guard.on_prompt = Some(Box::new(|s, _| {
            s.active = true;
            s.messages = page(&[
                assistant_row("msg_big", &"B".repeat(2048), None),
                user_row("msg_u1", "huge"),
            ]);
        }));
    }
    let (endpoint2, server2) = spawn_mock(Arc::clone(&state2)).await?;
    let (tx2, rx2) = mpsc::channel(8);
    tx2.send(StdinFrame::Line(
        br#"{"type":"prompt","id":"p1","text":"huge"}"#.to_vec(),
    ))
    .await?;
    let runner2 = mock_runner(&endpoint2, small_limits)?;
    let mut out2 = BoundedOutput::new(Vec::new(), Vec::new(), OutputMode::Jsonl, small_limits);
    let Err(err) = run_with_frames(&runner2, "ses_1".parse()?, rx2, &mut out2).await else {
        return Err("must fail on per-turn stdout cap".into());
    };
    server2.abort();
    assert!(matches!(
        err,
        RunError::Output(OutputError::StdoutBytes { maximum: 900 })
    ));
    assert_eq!(
        state2.lock().await.interrupt_count,
        1,
        "output cap overflow must interrupt active server turn"
    );
    let frames2 = parse_ndjson(&out2.into_parts().0)?;
    assert!(
        frames2
            .iter()
            .any(|f| f["type"] == "error" && f["code"] == "output_bound"),
        "expected typed output_bound error frame: {frames2:?}"
    );
    Ok(())
}

#[tokio::test]
async fn flapping_sse_stream_hits_reconnect_bound_even_with_server_connected() -> TestResult {
    let state = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state.lock().await;
        guard.on_prompt = Some(Box::new(|s, _| {
            s.active = true;
        }));
        for i in 0..15 {
            guard.sse_queue.push_back((
                false,
                format!(
                    "event: message\ndata: {{\"type\":\"server.connected\",\"id\":\"evt_{i}\",\"data\":{{}}}}\n\n\
event: message\ndata: {{\"type\":\"session.status\",\"id\":\"evt_busy_{i}\",\"created\":1,\"data\":{{\"sessionID\":\"ses_1\",\"status\":{{\"type\":\"busy\"}}}}}}\n\n\
event: message\ndata: {{\"type\":\"session.status\",\"id\":\"evt_retry_{i}\",\"created\":1,\"data\":{{\"sessionID\":\"ses_1\",\"status\":{{\"type\":\"retry\",\"attempt\":1,\"message\":\"wait\",\"next\":2}}}}}}\n\n"
                ),
            ));
        }
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    tx.send(StdinFrame::Line(
        br#"{"type":"prompt","id":"p1","text":"flap"}"#.to_vec(),
    ))
    .await?;
    let runner = mock_runner(&endpoint, CliLimits::production())?;
    let mut out = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    let Err(err) = tokio::time::timeout(
        Duration::from_secs(5),
        run_with_frames(&runner, "ses_1".parse()?, rx, &mut out),
    )
    .await?
    else {
        return Err("flapping SSE must hit reconnect bound".into());
    };
    server.abort();
    assert!(matches!(err, RunError::SseReconnectBound { .. }), "{err:?}");
    let frames = parse_ndjson(&out.into_parts().0)?;
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "error" && f["code"] == "sse_reconnect_bound"),
        "expected sse_reconnect_bound error frame: {frames:?}"
    );
    Ok(())
}

#[tokio::test]
async fn auto_reply_tolerates_409_race_and_attach_seeds_without_replaying_old_history() -> TestResult
{
    let state = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state.lock().await;
        guard.messages = page(&[
            assistant_row("msg_old_a", "ancient-history-reply", None),
            user_row("msg_old_u", "ancient-history-prompt"),
        ]);
        guard.permission_reply_status = 409;
        guard.on_prompt = Some(Box::new(|s, _| {
            s.active = true;
            s.permissions = pending_permission_page(true);
        }));
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    let state_finish = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p1","text":"fresh prompt"}"#.to_vec(),
        ))
        .await?;
        tokio::time::sleep(Duration::from_millis(260)).await;
        {
            let mut s = state_finish.lock().await;
            s.active = false;
            s.permissions = r#"{"data":[],"hasMore":false}"#.to_owned();
            s.messages = page(&[
                assistant_row("msg_a1", "fresh-reply", None),
                user_row("msg_u1", "fresh prompt"),
                assistant_row("msg_old_a", "ancient-history-reply", None),
                user_row("msg_old_u", "ancient-history-prompt"),
            ]);
        }
        tokio::time::sleep(Duration::from_millis(260)).await;
        tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
            .await?;
        TestResult::Ok(())
    });
    let runner = mock_runner(&endpoint, CliLimits::production())?.with_auto(AutoReply::Auto);
    let mut out = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    run_with_frames(&runner, "ses_1".parse()?, rx, &mut out).await?;
    driver.await??;
    server.abort();
    let raw = String::from_utf8(out.into_parts().0)?;
    assert!(
        !raw.contains("ancient-history-reply"),
        "existing session history must be seeded without replaying: {raw}"
    );
    assert!(
        raw.contains("fresh-reply"),
        "new reply must be emitted: {raw}"
    );
    let frames = parse_ndjson(raw.as_bytes())?;
    assert!(frames
        .iter()
        .any(|f| f["type"] == "turn_complete" && f["status"] == "completed"));
    Ok(())
}

#[tokio::test]
async fn an_automatic_refusal_ends_a_closed_stream_with_the_refused_exit() -> TestResult {
    let state = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state.lock().await;
        guard.permission_reply_status = 204;
        // Without its policy the request cannot be approved automatically.
        guard.permissions = pending_permission_page(false);
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
        .await?;
    let runner = mock_runner(&endpoint, CliLimits::production())?.with_auto(AutoReply::Auto);
    let mut out = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    let result = run_with_frames(&runner, "ses_1".parse()?, rx, &mut out).await;
    server.abort();
    assert!(
        matches!(&result, Err(RunError::PermissionRefused(request)) if request.contains("fs.modify")),
        "{result:?}"
    );
    Ok(())
}

#[tokio::test]
async fn interrupt_reaches_server_promptly_while_observer_reads_wait_on_busy_history() -> TestResult
{
    let state = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state.lock().await;
        guard.messages_503_retry_after = 2;
        guard.on_prompt = Some(Box::new(|s, _| {
            s.active = true;
            s.messages_503_hold = true;
            s.messages = page(&[user_row("msg_u1", "slow")]);
        }));
        guard.on_interrupt = Some(Box::new(|s| {
            s.active = false;
            s.messages_503_hold = false;
            s.messages = page(&[
                assistant_row("msg_a1", "", Some(("aborted", "interrupted"))),
                user_row("msg_u1", "slow"),
            ]);
        }));
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    let state_watch = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p1","text":"slow"}"#.to_vec(),
        ))
        .await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while state_watch.lock().await.messages_503_count < 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        let sent = tokio::time::Instant::now();
        tx.send(StdinFrame::Line(
            br#"{"type":"interrupt","id":"i1"}"#.to_vec(),
        ))
        .await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            while state_watch.lock().await.interrupt_count < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert!(
            sent.elapsed() < Duration::from_secs(2),
            "interrupt took {:?} while history-read was 503",
            sent.elapsed()
        );
        tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
            .await?;
        TestResult::Ok(())
    });
    let runner = mock_runner(&endpoint, CliLimits::production())?.for_task();
    let mut out = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        run_with_frames(&runner, "ses_1".parse()?, rx, &mut out),
    )
    .await??;
    driver.await??;
    server.abort();
    let frames = parse_ndjson(&out.into_parts().0)?;
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "ack" && f["id"] == "i1" && f["command"] == "interrupt"),
        "{frames:?}"
    );
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "turn_complete" && f["status"] == "interrupted"),
        "{frames:?}"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn slow_read_from_durable_event_does_not_trip_terminal_timeout() -> TestResult {
    let (sse_tx, sse_rx) = mpsc::unbounded_channel();
    let state = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state.lock().await;
        guard.sse_live = Some(sse_rx);
        guard.messages_503_retry_after = 10;
        guard.complete_after_active_polls = Some(2);
        let sse_tx = sse_tx.clone();
        guard.on_prompt = Some(Box::new(move |s, _| {
            s.active = true;
            s.messages_503_remaining = 35;
            let _ = sse_tx.send(
                "event: message\ndata: {\"type\":\"session.step.started\",\"id\":\"evt_step\",\"version\":1,\"sessionID\":\"ses_1\",\"seq\":1,\"data\":{}}\n\n"
                    .to_owned(),
            );
        }));
    }
    let (endpoint, server) = spawn_paced_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    let driver = tokio::spawn(async move {
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p1","text":"durable"}"#.to_vec(),
        ))
        .await?;
        tokio::time::sleep(Duration::from_secs(360)).await;
        tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
            .await?;
        TestResult::Ok(())
    });
    let client = ApiClient::loopback_within(
        ClientEndpoint::attributed_loopback(&endpoint)?,
        None,
        CliLimits::production(),
        Duration::from_secs(30),
        Duration::from_secs(600),
    )?;
    let runner = Runner::new(client).for_task();
    let mut out = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    let started = tokio::time::Instant::now();
    run_with_frames(&runner, "ses_1".parse()?, rx, &mut out).await?;
    driver.await??;
    drop(sse_tx);
    server.abort();
    assert!(
        started.elapsed() >= Duration::from_secs(340),
        "expected >300s busy read wait, got {:?}",
        started.elapsed()
    );
    let frames = parse_ndjson(&out.into_parts().0)?;
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "turn_complete" && f["status"] == "completed"),
        "{frames:?}"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn quiet_turns_require_a_live_wait_and_no_unanswered_permission() -> TestResult {
    for (command_running, provider_waiting, asking, recovered) in [
        (true, false, true, false),
        (false, true, true, false),
        (false, false, false, false),
        (false, true, false, false),
        (false, false, false, true),
    ] {
        let (events, live) = mpsc::unbounded_channel();
        let completes = provider_waiting && !asking;
        let state = Arc::new(Mutex::new(MockState {
            command_running,
            provider_waiting,
            complete_after_active_polls: completes.then_some(1600),
            sse_live: Some(live),
            on_prompt: Some(Box::new(move |s, _| {
                s.active = true;
                if asking {
                    s.permissions = pending_permission_page(true);
                }
                let retry = serde_json::json!({"type":"session.status","id":"evt_retry","created":1,
                "data":{"sessionID":"ses_1","status":{"type":"retry","attempt":3,"message":"slow response","next":2}}});
                let _ = events.send(format!("event: message\ndata: {retry}\n\n"));
                if recovered {
                    let delta = serde_json::json!({"type":"session.reasoning.delta","id":"evt_live","created":2,
                        "data":{"sessionID":"ses_1","messageID":"msg_1","ordinal":0,"delta":"x"}});
                    let _ = events.send(format!("event: message\ndata: {delta}\n\n"));
                }
            })),
            ..MockState::default()
        }));
        let (endpoint, server) = spawn_paced_mock(state).await?;
        let (tx, rx) = mpsc::channel(8);
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p1","text":"ask"}"#.to_vec(),
        ))
        .await?;
        let limits = CliLimits::production();
        // One event stream lasts the whole wait, so only the quiet polls can end it.
        let client = ApiClient::loopback_within(
            ClientEndpoint::attributed_loopback(&endpoint)?,
            None,
            limits,
            Duration::from_secs(30),
            Duration::from_secs(600),
        )?;
        let runner = Runner::new(client).for_task();
        let mut out = BoundedOutput::new(Vec::new(), Vec::new(), OutputMode::Jsonl, limits);
        let run = run_with_frames(&runner, "ses_1".parse()?, rx, &mut out);
        let close = async {
            if completes {
                tokio::time::sleep(Duration::from_secs(400)).await;
                tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
                    .await?;
            }
            TestResult::Ok(())
        };
        let (ended, closed) =
            tokio::join!(tokio::time::timeout(Duration::from_secs(900), run), close);
        closed?;
        let ended = ended?;
        server.abort();
        match ended {
            Ok(()) if completes => assert_eq!(
                turn_statuses(&parse_ndjson(&out.into_parts().0)?),
                ["completed"]
            ),
            Err(RunError::TerminalTimeout { pending, .. }) if !completes => {
                assert_eq!(
                    pending.contains("per_1: fs.modify on a.txt"),
                    asking,
                    "{pending}"
                );
                for text in ["provider was not answering", "attempt 3 (slow response)"] {
                    assert_eq!(pending.contains(text), !asking && !recovered, "{pending}");
                }
            }
            other => return Err(format!("unexpected quiet turn result: {other:?}").into()),
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn rejected_reply_during_provider_poll_does_not_restart_the_watchdog() -> TestResult {
    let state = Arc::new(Mutex::new(MockState {
        provider_waiting: true,
        permission_reply_status: 409,
        on_prompt: Some(Box::new(|s, _| {
            s.active = true;
            s.permissions = pending_permission_page(false);
        })),
        ..MockState::default()
    }));
    let (endpoint, server) = spawn_paced_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    tx.send(StdinFrame::Line(
        br#"{"type":"prompt","text":"ask"}"#.to_vec(),
    ))
    .await?;
    let limits = CliLimits::production();
    let runner = Runner::new(ApiClient::loopback_within(
        ClientEndpoint::attributed_loopback(&endpoint)?,
        None,
        limits,
        Duration::from_secs(30),
        Duration::from_secs(600),
    )?)
    .for_task();
    let mut out = BoundedOutput::new(Vec::new(), Vec::new(), OutputMode::Jsonl, limits);
    let reject = async {
        tokio::time::sleep(Duration::from_secs(150)).await;
        let hold = Arc::new(tokio::sync::Notify::new());
        state.lock().await.active_hold = Some(Arc::clone(&hold));
        wait_mock(&state, |s| s.active_held_count > 0).await?;
        tx.send(StdinFrame::Line(
            br#"{"type":"permission","request_id":"per_1","decision":"once"}"#.to_vec(),
        ))
        .await?;
        wait_mock(&state, |s| s.permission_reply_count > 0).await?;
        state.lock().await.active_hold = None;
        hold.notify_one();
        TestResult::Ok(())
    };
    // Restarting the clock on that activity response would defer expiry to 450s.
    let run = run_with_frames(&runner, "ses_1".parse()?, rx, &mut out);
    let (ended, rejected) =
        tokio::join!(tokio::time::timeout(Duration::from_secs(375), run), reject);
    server.abort();
    rejected?;
    assert!(
        matches!(ended?, Err(RunError::TerminalTimeout { pending, .. }) if pending.contains("per_1"))
    );
    assert!(parse_ndjson(&out.into_parts().0)?
        .iter()
        .any(|f| f["code"] == "permission_rejected"));
    Ok(())
}

async fn wait_mock(state: &Mutex<MockState>, ready: impl Fn(&MockState) -> bool) -> TestResult {
    // Waits in real time, so a paused clock neither moves for this nor ends it.
    for _ in 0..500 {
        if ready(&*state.lock().await) {
            return Ok(());
        }
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(10))).await?;
    }
    Err("the mock did not reach the awaited state".into())
}

async fn run_bidi_observing(
    endpoint: &str,
    rx: mpsc::Receiver<StdinFrame>,
) -> TestResult<Vec<Value>> {
    let runner = mock_runner(endpoint, CliLimits::production())?.for_task();
    let mut out = BoundedOutput::new(
        Vec::new(),
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        run_with_frames(&runner, "ses_1".parse()?, rx, &mut out),
    )
    .await??;
    parse_ndjson(&out.into_parts().0)
}

#[tokio::test]
async fn interrupt_does_not_overtake_queued_prompt_while_history_is_503() -> TestResult {
    let state = Arc::new(Mutex::new(MockState::default()));
    {
        let mut guard = state.lock().await;
        guard.hold_messages_after_seed = true;
        guard.on_prompt = Some(Box::new(|s, _| {
            s.active = true;
            s.messages = page(&[user_row("msg_u1", "queued")]);
        }));
        guard.on_interrupt = Some(Box::new(|s| {
            s.active = false;
            s.messages = page(&[
                assistant_row("msg_a1", "", Some(("aborted", "interrupted"))),
                user_row("msg_u1", "queued"),
            ]);
        }));
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    let watch = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        wait_mock(&watch, |s| s.messages_503_count >= 1).await?;
        for line in [
            r#"{"type":"prompt","id":"p1","text":"queued"}"#,
            r#"{"type":"interrupt","id":"i1"}"#,
            r#"{"type":"close","id":"c1"}"#,
        ] {
            tx.send(StdinFrame::Line(line.into())).await?;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut guard = watch.lock().await;
        assert_eq!((guard.prompt_count, guard.interrupt_count), (0, 0));
        guard.messages_503_hold = false;
        TestResult::Ok(())
    });
    let frames = run_bidi_observing(&endpoint, rx).await?;
    driver.await??;
    server.abort();
    let p_pos = frames
        .iter()
        .position(|f| f["type"] == "ack" && f["id"] == "p1");
    let i_pos = frames
        .iter()
        .position(|f| f["type"] == "ack" && f["id"] == "i1");
    assert!(
        p_pos.is_some() && i_pos > p_pos,
        "ack order drifted: {frames:?}"
    );
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "turn_complete" && f["status"] == "interrupted"),
        "{frames:?}"
    );
    Ok(())
}

fn two_turn_mock_state(turn1_active: bool) -> Arc<Mutex<MockState>> {
    Arc::new(Mutex::new(MockState {
        on_prompt: Some(Box::new(move |s, n| {
            if n == 1 {
                s.active = turn1_active;
                s.messages = page(&[
                    assistant_row("msg_a1", "first done", None),
                    user_row("msg_u1", "first"),
                ]);
            } else {
                s.active = true;
                s.messages = page(&[
                    user_row("msg_u2", "second"),
                    assistant_row("msg_a1", "first done", None),
                    user_row("msg_u1", "first"),
                ]);
            }
        })),
        on_interrupt: Some(Box::new(|s| {
            s.active = false;
            s.messages = page(&[
                assistant_row("msg_a2", "", Some(("aborted", "interrupted"))),
                user_row("msg_u2", "second"),
                assistant_row("msg_a1", "first done", None),
                user_row("msg_u1", "first"),
            ]);
        })),
        ..Default::default()
    }))
}

fn turn_statuses(frames: &[Value]) -> Vec<&str> {
    frames
        .iter()
        .filter(|f| f["type"] == "turn_complete")
        .filter_map(|f| f["status"].as_str())
        .collect()
}

fn ack_pos(frames: &[Value], id: &str) -> Option<usize> {
    frames
        .iter()
        .position(|f| f["type"] == "ack" && f["id"] == id)
}

#[tokio::test]
async fn interrupt_does_not_overtake_preparing_prompt_during_settlement() -> TestResult {
    // Phase B: handle_prompt -> settle_if_inactive takes active_turn then hits 503 messages.
    // Pre-queueing p1 and p2 plus gating 503 on inactive /active avoids racing the 200ms poll.
    let state = two_turn_mock_state(false);
    state.lock().await.hold_messages_on_inactive = true;
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    tx.send(StdinFrame::Line(
        br#"{"type":"prompt","id":"p1","text":"first"}"#.to_vec(),
    ))
    .await?;
    tx.send(StdinFrame::Line(
        br#"{"type":"prompt","id":"p2","text":"second"}"#.to_vec(),
    ))
    .await?;
    let watch = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        wait_mock(&watch, |s| s.messages_503_count >= 1).await?;
        tx.send(StdinFrame::Line(
            br#"{"type":"interrupt","id":"i2"}"#.to_vec(),
        ))
        .await?;
        tx.send(StdinFrame::Line(br#"{"type":"close","id":"c2"}"#.to_vec()))
            .await?;
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut guard = watch.lock().await;
        assert_eq!((guard.prompt_count, guard.interrupt_count), (1, 0));
        guard.messages_503_hold = false;
        TestResult::Ok(())
    });
    let frames = run_bidi_observing(&endpoint, rx).await?;
    driver.await??;
    server.abort();
    assert!(
        ack_pos(&frames, "p2").is_some() && ack_pos(&frames, "i2") > ack_pos(&frames, "p2"),
        "{frames:?}"
    );
    assert_eq!(
        turn_statuses(&frames),
        vec!["completed", "interrupted"],
        "{frames:?}"
    );
    Ok(())
}

#[tokio::test]
async fn control_frames_do_not_overtake_preparing_prompt_during_activity_check() -> TestResult {
    // Phase A: handle_prompt -> settle_if_inactive awaits /api/session/active while active_turn is still Some(turn1).
    let state = two_turn_mock_state(false);
    let hold = Arc::new(tokio::sync::Notify::new());
    state.lock().await.active_hold = Some(Arc::clone(&hold));
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    tx.send(StdinFrame::Line(
        br#"{"type":"prompt","id":"p1","text":"first"}"#.to_vec(),
    ))
    .await?;
    tx.send(StdinFrame::Line(
        br#"{"type":"prompt","id":"p2","text":"second"}"#.to_vec(),
    ))
    .await?;
    let watch = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        wait_mock(&watch, |s| s.active_held_count >= 1).await?;
        tx.send(StdinFrame::Line(
            br#"{"type":"interrupt","id":"i2"}"#.to_vec(),
        ))
        .await?;
        tx.send(StdinFrame::Line(br#"{"type":"close","id":"c2"}"#.to_vec()))
            .await?;
        tokio::time::sleep(Duration::from_millis(80)).await;
        {
            let mut guard = watch.lock().await;
            assert_eq!((guard.prompt_count, guard.interrupt_count), (1, 0));
            guard.active_hold = None;
        }
        hold.notify_one();
        TestResult::Ok(())
    });
    let frames = run_bidi_observing(&endpoint, rx).await?;
    driver.await??;
    server.abort();
    let (p2, i2, c2) = (
        ack_pos(&frames, "p2"),
        ack_pos(&frames, "i2"),
        ack_pos(&frames, "c2"),
    );
    assert!(
        p2.is_some() && i2 > p2 && c2 > i2,
        "ack order drifted: {frames:?}"
    );
    assert_eq!(state.lock().await.interrupt_count, 1);
    assert_eq!(
        turn_statuses(&frames),
        vec!["completed", "interrupted"],
        "{frames:?}"
    );
    Ok(())
}

#[tokio::test]
async fn queued_prompt_and_eof_during_active_turn_read_preserve_fifo_order() -> TestResult {
    // Queued variant + EOF: while active_turn is Some(turn1) and poll sync_durable waits on 503,
    // p2 followed by EOF must defer EOF behind p2 so Turn 1 completes and Turn 2 is interrupted.
    let state = two_turn_mock_state(false);
    {
        let mut guard = state.lock().await;
        let inner = guard.on_prompt.take();
        guard.on_prompt = Some(Box::new(move |s, n| {
            if let Some(cb) = inner.as_ref() {
                cb(s, n);
            }
            if n == 1 {
                s.messages_503_hold = true;
            }
        }));
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    let watch = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p1","text":"first"}"#.to_vec(),
        ))
        .await?;
        wait_mock(&watch, |s| s.messages_503_count >= 1).await?;
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p2","text":"second"}"#.to_vec(),
        ))
        .await?;
        drop(tx);
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut guard = watch.lock().await;
        assert_eq!((guard.prompt_count, guard.interrupt_count), (1, 0));
        guard.messages_503_hold = false;
        TestResult::Ok(())
    });
    let frames = run_bidi_observing(&endpoint, rx).await?;
    driver.await??;
    server.abort();
    assert!(
        ack_pos(&frames, "p2").is_some(),
        "p2 must be admitted before EOF: {frames:?}"
    );
    assert_eq!(state.lock().await.interrupt_count, 1);
    assert_eq!(
        turn_statuses(&frames),
        vec!["completed", "interrupted"],
        "{frames:?}"
    );
    Ok(())
}

#[tokio::test]
async fn parallel_permissions_under_503_hold_drain_and_do_not_block_interrupt() -> TestResult {
    let perm_hold = Arc::new(tokio::sync::Notify::new());
    let state = Arc::new(Mutex::new(MockState {
        permission_hold: Some(Arc::clone(&perm_hold)),
        on_prompt: Some(Box::new(|s, _| {
            s.active = true;
            s.messages_503_hold = true;
            s.messages = page(&[user_row("msg_u1", "work")]);
        })),
        on_interrupt: Some(Box::new(|s| {
            s.active = false;
            s.messages = page(&[
                assistant_row("msg_a1", "", Some(("aborted", "interrupted"))),
                user_row("msg_u1", "work"),
            ]);
        })),
        ..Default::default()
    }));
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    let watch = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p1","text":"work"}"#.to_vec(),
        ))
        .await?;
        wait_mock(&watch, |s| s.messages_503_count >= 1).await?;
        tx.send(StdinFrame::Line(
            br#"{"type":"permission","id":"k1","request_id":"per_1","decision":"once"}"#.to_vec(),
        ))
        .await?;
        wait_mock(&watch, |s| s.permission_held_count >= 1).await?;
        tx.send(StdinFrame::Line(
            br#"{"type":"permission","id":"k2","request_id":"per_2","decision":"once"}"#.to_vec(),
        ))
        .await?;
        tokio::time::sleep(Duration::from_millis(40)).await;
        // Send interrupt BEFORE releasing perm_hold while k1 is in flight and k2 is buffered.
        tx.send(StdinFrame::Line(
            br#"{"type":"interrupt","id":"i1"}"#.to_vec(),
        ))
        .await?;
        wait_mock(&watch, |s| s.interrupt_count >= 1).await?;
        assert!(
            watch.lock().await.messages_503_hold,
            "503 hold still active"
        );
        watch.lock().await.permission_hold = None;
        perm_hold.notify_one();
        wait_mock(&watch, |s| s.permission_reply_count >= 2).await?;
        assert!(
            watch.lock().await.messages_503_hold,
            "503 hold still active during k2 drain"
        );
        watch.lock().await.messages_503_hold = false;
        tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
            .await?;
        TestResult::Ok(())
    });
    let frames = run_bidi_observing(&endpoint, rx).await?;
    driver.await??;
    server.abort();
    let (i1, k1, k2) = (
        ack_pos(&frames, "i1"),
        ack_pos(&frames, "k1"),
        ack_pos(&frames, "k2"),
    );
    assert!(
        i1.is_some() && k1 > i1 && k2 > k1,
        "ack order drifted: {frames:?}"
    );
    assert_eq!(turn_statuses(&frames), vec!["interrupted"], "{frames:?}");
    Ok(())
}

#[tokio::test]
async fn permission_reply_followed_by_close_and_eof_does_not_interrupt_approved_turn() -> TestResult
{
    let perm_hold = Arc::new(tokio::sync::Notify::new());
    let state = Arc::new(Mutex::new(MockState {
        permission_hold: Some(Arc::clone(&perm_hold)),
        on_prompt: Some(Box::new(|s, _| {
            s.active = true;
            s.permissions = pending_permission_page(false);
            s.messages = page(&[user_row("msg_u1", "write")]);
        })),
        on_permission: Some(Box::new(|s| {
            s.permissions = r#"{"data":[],"hasMore":false}"#.to_owned();
            s.active = false;
            s.messages = page(&[
                assistant_row("msg_a1", "approved work", None),
                user_row("msg_u1", "write"),
            ]);
        })),
        ..Default::default()
    }));
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    let watch = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p1","text":"write"}"#.to_vec(),
        ))
        .await?;
        // Waiting for the poll's /active request proves sync_permissions already finished
        // processing the pending per_1 page into permissions.last.
        wait_mock(&watch, |s| s.active_request_count >= 1).await?;
        tx.send(StdinFrame::Line(
            br#"{"type":"permission","id":"k1","request_id":"per_1","decision":"once"}"#.to_vec(),
        ))
        .await?;
        wait_mock(&watch, |s| s.permission_held_count >= 1).await?;
        tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
            .await?;
        drop(tx);
        tokio::time::sleep(Duration::from_millis(60)).await;
        {
            let mut guard = watch.lock().await;
            assert_eq!(
                guard.interrupt_count, 0,
                "close+EOF must not interrupt while k1 is in flight"
            );
            guard.permission_hold = None;
        }
        perm_hold.notify_one();
        TestResult::Ok(())
    });
    let frames = run_bidi_observing(&endpoint, rx).await?;
    driver.await??;
    server.abort();
    assert_eq!(state.lock().await.interrupt_count, 0);
    assert_eq!(state.lock().await.permission_reply_count, 1);
    assert!(
        ack_pos(&frames, "c1").is_some() && ack_pos(&frames, "k1").is_some(),
        "{frames:?}"
    );
    assert_eq!(turn_statuses(&frames), vec!["completed"], "{frames:?}");
    Ok(())
}

#[tokio::test]
async fn queued_prompt_while_turn1_still_running_returns_turn_active_then_interrupts_turn1(
) -> TestResult {
    let state = two_turn_mock_state(true);
    {
        let mut guard = state.lock().await;
        let inner = guard.on_prompt.take();
        guard.on_prompt = Some(Box::new(move |s, n| {
            if let Some(cb) = inner.as_ref() {
                cb(s, n);
            }
            if n == 1 {
                s.messages_503_hold = true;
            }
        }));
    }
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    let watch = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p1","text":"first"}"#.to_vec(),
        ))
        .await?;
        wait_mock(&watch, |s| s.messages_503_count >= 1).await?;
        for line in [
            r#"{"type":"prompt","id":"p2","text":"second"}"#,
            r#"{"type":"interrupt","id":"i2"}"#,
            r#"{"type":"close","id":"c2"}"#,
        ] {
            tx.send(StdinFrame::Line(line.into())).await?;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut guard = watch.lock().await;
        assert_eq!((guard.prompt_count, guard.interrupt_count), (1, 0));
        guard.messages_503_hold = false;
        TestResult::Ok(())
    });
    let frames = run_bidi_observing(&endpoint, rx).await?;
    driver.await??;
    server.abort();
    let p2_err = frames
        .iter()
        .position(|f| f["type"] == "error" && f["id"] == "p2" && f["code"] == "turn_active");
    let (i2, c2) = (ack_pos(&frames, "i2"), ack_pos(&frames, "c2"));
    assert!(p2_err.is_some() && i2 > p2_err && c2 > i2, "{frames:?}");
    assert_eq!(state.lock().await.prompt_count, 1);
    assert_eq!(state.lock().await.interrupt_count, 1);
    assert_eq!(turn_statuses(&frames), vec!["interrupted"], "{frames:?}");
    Ok(())
}

struct TapWriter {
    buf: Vec<u8>,
    tx: mpsc::UnboundedSender<String>,
}

impl Write for TapWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        let _ = self.tx.send(String::from_utf8_lossy(data).into_owned());
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn close_and_eof_after_permission_ack_while_history_503_do_not_interrupt() -> TestResult {
    let state = Arc::new(Mutex::new(MockState {
        on_prompt: Some(Box::new(|s, _| {
            s.active = true;
            s.permissions = pending_permission_page(false);
            s.messages = page(&[user_row("msg_u1", "write")]);
        })),
        on_permission: Some(Box::new(|s| {
            s.permissions = r#"{"data":[],"hasMore":false}"#.to_owned();
            s.active = false;
            s.messages = page(&[
                assistant_row("msg_a1", "approved work", None),
                user_row("msg_u1", "write"),
            ]);
        })),
        ..Default::default()
    }));
    let (endpoint, server) = spawn_mock(Arc::clone(&state)).await?;
    let (tx, rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let watch = Arc::clone(&state);
    let driver = tokio::spawn(async move {
        tx.send(StdinFrame::Line(
            br#"{"type":"prompt","id":"p1","text":"write"}"#.to_vec(),
        ))
        .await?;
        // Prove sync_permissions already populated permissions.last with pending per_1.
        wait_mock(&watch, |s| s.active_request_count >= 1).await?;
        watch.lock().await.messages_503_hold = true;
        wait_mock(&watch, |s| s.messages_503_count >= 1).await?;
        tx.send(StdinFrame::Line(
            br#"{"type":"permission","id":"k1","request_id":"per_1","decision":"once"}"#.to_vec(),
        ))
        .await?;
        // Wait for ack(k1) on stdout so in_permission_reply has returned to false while 503 holds.
        let mut seen = String::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !seen.contains(r#""id":"k1""#) {
                let Some(chunk) = out_rx.recv().await else {
                    break;
                };
                seen.push_str(&chunk);
            }
        })
        .await?;
        tokio::task::yield_now().await;
        assert!(
            watch.lock().await.messages_503_hold,
            "503 hold still active after ack(k1)"
        );
        tx.send(StdinFrame::Line(br#"{"type":"close","id":"c1"}"#.to_vec()))
            .await?;
        drop(tx);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let mut guard = watch.lock().await;
        assert_eq!(
            guard.interrupt_count, 0,
            "post-ack close+EOF must not interrupt"
        );
        guard.messages_503_hold = false;
        TestResult::Ok(())
    });
    let runner = mock_runner(&endpoint, CliLimits::production())?.for_task();
    let mut out = BoundedOutput::new(
        TapWriter {
            buf: Vec::new(),
            tx: out_tx,
        },
        Vec::new(),
        OutputMode::Jsonl,
        CliLimits::production(),
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        run_with_frames(&runner, "ses_1".parse()?, rx, &mut out),
    )
    .await??;
    driver.await??;
    server.abort();
    let frames = parse_ndjson(&out.into_parts().0.buf)?;
    assert_eq!(state.lock().await.interrupt_count, 0);
    assert_eq!(state.lock().await.permission_reply_count, 1);
    let (k1, c1) = (ack_pos(&frames, "k1"), ack_pos(&frames, "c1"));
    assert!(k1.is_some() && c1 > k1, "{frames:?}");
    assert_eq!(turn_statuses(&frames), vec!["completed"], "{frames:?}");
    Ok(())
}
