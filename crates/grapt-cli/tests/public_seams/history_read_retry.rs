//! Loopback regression tests for transient `503 ServiceUnavailableError` (`history-read`)
//! retries on durable reads and session lookups.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use grapt_cli::ApiClientError;
use http::StatusCode;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

use super::*;

const HISTORY_READ_503: &str = r#"{"_tag":"ServiceUnavailableError","message":"service unavailable","service":"history-read"}"#;
const PROVIDER_SETUP_503: &str = r#"{"_tag":"ServiceUnavailableError","message":"service unavailable","service":"provider-setup"}"#;
const PROMPT_ACCEPTED: &str = r#"{"data":{"admittedSeq":1,"id":"msg_user","sessionID":"ses_a","timeCreated":1.0,"type":"user","data":{"text":"hello"},"delivery":"queue"}}"#;
const SESSION_BODY: &str = r#"{"data":{"id":"ses_a","projectID":"prj_a","cost":0.0,"tokens":{"input":0.0,"output":0.0,"reasoning":0.0,"cache":{"read":0.0,"write":0.0}},"time":{"created":1.0,"updated":1.0},"title":"t","location":{"directory":"/w"},"model":{"providerID":"p","id":"m"}}}"#;
const HISTORY_DONE: &str = r#"{"data":[{"type":"assistant","id":"msg_asst","time":{"created":2.0,"completed":3.0},"agent":"default","model":{"providerID":"p","id":"m"},"content":[{"type":"text","text":"DONE_OK"}]},{"type":"user","id":"msg_user","time":{"created":1.0},"text":"hello"}],"cursor":{}}"#;
const NO_PERMISSIONS: &str = r#"{"data":[],"hasMore":false}"#;
const SETTLED: &str = r#"{"data":{}}"#;

fn ok_json(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn unavailable_json(body: &str, retry_after: Option<&str>) -> String {
    let header = retry_after
        .map(|seconds| format!("Retry-After: {seconds}\r\n"))
        .unwrap_or_default();
    format!(
        "HTTP/1.1 503 Service Unavailable\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn empty_reply(status: &str) -> String {
    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

struct FlakyServer {
    endpoint: String,
    session_times: Arc<Mutex<Vec<Instant>>>,
    message_times: Arc<Mutex<Vec<Instant>>>,
    shutdown: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), String>>,
}

async fn spawn_flaky_history_server(health: String) -> TestResult<FlakyServer> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let session_times: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(Vec::new()));
    let message_times: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(Vec::new()));
    let s_times = Arc::clone(&session_times);
    let m_times = Arc::clone(&message_times);
    let (shutdown, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let task = tokio::spawn(async move {
        let mut held: Vec<TcpStream> = Vec::new();
        let mut session_hits = 0_u32;
        let mut message_hits = 0_u32;
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break; };
                    let Ok(request) = support::read_request(&mut stream).await else {
                        continue;
                    };
                    let line = request.lines().next().unwrap_or_default().to_owned();
                    if line.starts_with("GET /api/event") {
                        let sse = concat!(
                            "HTTP/1.1 200 OK\r\n",
                            "Content-Type: text/event-stream\r\n",
                            "Connection: close\r\n\r\n",
                            "event: message\ndata: {\"type\":\"session.status\",\"id\":\"evt_1\",\"created\":1,\"data\":{\"sessionID\":\"ses_a\",\"status\":{\"type\":\"idle\"}}}\n\n"
                        );
                        let _ = stream.write_all(sse.as_bytes()).await;
                        held.push(stream);
                        continue;
                    }
                    let response = if line.starts_with("GET /api/health ") {
                        ok_json(&health)
                    } else if line.starts_with("GET /api/session/ses_a ") {
                        session_hits += 1;
                        if let Ok(mut guard) = s_times.lock() {
                            guard.push(Instant::now());
                        }
                        if session_hits == 1 {
                            unavailable_json(HISTORY_READ_503, Some("1"))
                        } else {
                            ok_json(SESSION_BODY)
                        }
                    } else if line.starts_with("POST /api/session/ses_a/model ") {
                        empty_reply("204 No Content")
                    } else if line.starts_with("POST /api/session/ses_a/prompt ") {
                        ok_json(PROMPT_ACCEPTED)
                    } else if line.starts_with("GET /api/session/ses_a/message") {
                        message_hits += 1;
                        if let Ok(mut guard) = m_times.lock() {
                            guard.push(Instant::now());
                        }
                        if message_hits == 1 {
                            unavailable_json(HISTORY_READ_503, Some("1"))
                        } else {
                            ok_json(HISTORY_DONE)
                        }
                    } else if line.starts_with("GET /api/session/ses_a/permission") {
                        ok_json(NO_PERMISSIONS)
                    } else if line.starts_with("GET /api/session/active") {
                        ok_json(SETTLED)
                    } else {
                        return Err(format!("unexpected request: {line}"));
                    };
                    let _ = stream.write_all(response.as_bytes()).await;
                }
                _ = &mut shutdown_rx => break,
            }
        }
        Ok(())
    });

    Ok(FlakyServer {
        endpoint,
        session_times,
        message_times,
        shutdown,
        task,
    })
}

fn assert_retried_after_wait(times: &Mutex<Vec<Instant>>, label: &str) -> TestResult {
    let log = times.lock().map_err(|_| format!("{label} lock poisoned"))?;
    assert!(
        log.len() >= 2,
        "expected {label} to retry after 503: len={}",
        log.len()
    );
    let waited = log[1].duration_since(log[0]);
    assert!(
        waited >= Duration::from_millis(900),
        "{label} did not honor Retry-After: 1 ({waited:?})"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_grapt_run_recovers_from_mid_run_history_read_503_over_loopback() -> TestResult {
    let root = Scratch::new("history-read-503-run")?;
    std::fs::write(root.path().join("service.conf"), b"fixture")?;
    let pid = std::process::id();
    let health = json!({
        "schema": "secode.api.health.v1",
        "pid": pid,
        "build": "retry-test",
        "environment": "test",
        "service_instance": "instance-live"
    })
    .to_string();

    let server = spawn_flaky_history_server(health).await?;
    write_discovery_fixture(root.path(), pid, &server.endpoint, "retry-test")?;

    let output = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_grapt-cli"))
            .args(["run", "--service"])
            .arg(root.path())
            .args([
                "--session",
                "ses_a",
                "--reasoning-effort",
                "low",
                "--jsonl",
                "--prompt",
                "hello",
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await??;

    let _ = server.shutdown.send(());
    server.task.await??;

    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "grapt run failed despite transient history-read 503 recovery; stderr={stderr}"
    );
    assert!(
        stdout.contains("DONE_OK"),
        "missing assistant reply: {stdout}"
    );
    assert!(
        stderr.contains("is busy (history-read)"),
        "expected busy retry notice on stderr: {stderr}"
    );
    assert!(
        !stderr.contains("is not answering"),
        "busy 503 must not claim the service is not answering: {stderr}"
    );

    assert_retried_after_wait(&server.session_times, "session lookup")?;
    assert_retried_after_wait(&server.message_times, "durable message read")?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn sustained_history_read_503_returns_original_503_not_transport_stalled() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let hits = Arc::new(AtomicU64::new(0));
    let hits_server = Arc::clone(&hits);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break; };
                    let Ok(_request) = support::read_request(&mut stream).await else {
                        continue;
                    };
                    hits_server.fetch_add(1, Ordering::Relaxed);
                    let reply = unavailable_json(HISTORY_READ_503, Some("1"));
                    let _ = stream.write_all(reply.as_bytes()).await;
                }
                _ = &mut shutdown_rx => break,
            }
        }
    });

    let api = client(&endpoint)?;
    let session_id: grapt_types::SessionId = "ses_a".parse()?;

    let started = Instant::now();
    let err = api
        .messages(&session_id)
        .await
        .err()
        .ok_or("expected sustained 503 to fail")?;
    let elapsed = started.elapsed();
    assert!(
        matches!(
            &err,
            ApiClientError::StatusDetail {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail,
            } if detail.contains("history-read")
        ),
        "expected original 503 StatusDetail (not TransportStalled), got: {err:?}"
    );
    assert_eq!(hits.load(Ordering::Relaxed), 6, "1 initial + 5 retries");
    assert!(
        elapsed >= Duration::from_secs(23) && elapsed <= Duration::from_secs(30),
        "expected bounded backoff 1+2+4+8+8=23s..=30s, got {elapsed:?}"
    );

    hits.store(0, Ordering::Relaxed);
    let started = Instant::now();
    let err = api
        .session(&session_id)
        .await
        .err()
        .ok_or("expected sustained session 503 to fail")?;
    let elapsed = started.elapsed();
    assert!(
        matches!(
            &err,
            ApiClientError::StatusDetail {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail,
            } if detail.contains("history-read")
        ),
        "expected original 503 StatusDetail on session lookup, got: {err:?}"
    );
    assert_eq!(hits.load(Ordering::Relaxed), 6, "1 initial + 5 retries");
    assert!(
        elapsed >= Duration::from_secs(23) && elapsed <= Duration::from_secs(30),
        "expected bounded backoff on session lookup, got {elapsed:?}"
    );

    let _ = shutdown_tx.send(());
    server.await?;
    Ok(())
}

#[tokio::test]
async fn non_history_read_503s_are_not_retried() -> TestResult {
    let session_id: grapt_types::SessionId = "ses_a".parse()?;

    let (endpoint, server) = spawn_server(vec![Script::json(
        "GET",
        "/api/session/ses_a/message",
        503,
        PROVIDER_SETUP_503,
    )])
    .await?;
    let err = client(&endpoint)?
        .messages(&session_id)
        .await
        .err()
        .ok_or("expected provider-setup error")?;
    assert!(
        matches!(err, ApiClientError::ProviderSetup),
        "unexpected error: {err:?}"
    );
    assert_eq!(server.await??.len(), 1);

    let (endpoint, server) = spawn_server(vec![Script::status(
        "GET",
        "/api/session/ses_a/message",
        503,
    )])
    .await?;
    let err = client(&endpoint)?
        .messages(&session_id)
        .await
        .err()
        .ok_or("expected bare 503 error")?;
    assert!(
        matches!(err, ApiClientError::Status(StatusCode::SERVICE_UNAVAILABLE)),
        "unexpected error: {err:?}"
    );
    assert_eq!(server.await??.len(), 1);
    Ok(())
}
