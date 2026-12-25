//! A transient `503 history-read`, retried by the compiled binary over loopback.
use super::acp_replay::{finish_fixture, RESUMED};
use super::*;
use std::time::Duration;
use tokio::time::Instant;

pub(super) const HISTORY_READ_503: &str = r#"{"_tag":"ServiceUnavailableError","message":"service unavailable","service":"history-read"}"#;
const PROVIDER_SETUP_503: &str = r#"{"_tag":"ServiceUnavailableError","message":"service unavailable","service":"provider-setup"}"#;
const SESSION: &str = r#"{"data":{"id":"ses_a","projectID":"prj_a","cost":0.0,"tokens":{"input":0.0,"output":0.0,"reasoning":0.0,"cache":{"read":0.0,"write":0.0}},"time":{"created":1.0,"updated":1.0},"title":"t","location":{"directory":"/w"},"model":{"providerID":"p","id":"m"}}}"#;
pub(super) const PROMPT: &str = r#"{"data":{"admittedSeq":1,"id":"msg_user","sessionID":"ses_a","timeCreated":1.0,"type":"user","data":{"text":"hello"},"delivery":"queue"}}"#;
const IDLE: &str = "event: message\ndata: {\"type\":\"session.status\",\"id\":\"evt_1\",\"created\":1,\"data\":{\"sessionID\":\"ses_a\",\"status\":{\"type\":\"idle\"}}}\n\n";
pub(super) const DONE: &str = r#"{"data":[{"type":"assistant","id":"msg_asst","time":{"created":2.0,"completed":3.0},"agent":"default","model":{"providerID":"p","id":"m"},"content":[{"type":"text","text":"DONE_OK"}]},{"type":"user","id":"msg_user","time":{"created":1.0},"text":"hello"}],"cursor":{}}"#;
const MESSAGES: &str = "/api/session/ses_a/message";

const EMPTY: &str = r#"{"data":[],"hasMore":false}"#;
const PERMISSION: &str = "/api/session/ses_a/permission";
const PENDING: &str = r#"{"data":[{"id":"per_1","sessionID":"ses_a","action":"fs.modify","resources":["a.txt"],"status":"pending","source":{"type":"tool","messageID":"msg_asst","callID":"call_1"},"metadata":{"policy":{"ownerFloor":false,"removesFiles":false}}}],"hasMore":false}"#;

/// The compiled binary's `run`, over `turn` once its Session is configured:
/// its stderr, how long it took, and the requests it sent. It must succeed.
async fn run_over(label: &str, turn: Vec<Script>) -> TestResult<(String, Duration, Vec<String>)> {
    let root = Scratch::new(label)?;
    std::fs::write(root.path().join("service.conf"), b"fixture")?;
    let (pid, build) = (std::process::id(), "retry-test");
    let health = serde_json::json!({"schema":"secode.api.health.v1","pid":pid,"build":build,
        "environment":"test","service_instance":"instance-live"});
    let get = |path: &str, status, body: &str| Script::json("GET", path, status, body);
    let mut scripts = vec![
        get("/api/health", 200, &health.to_string()),
        get("/api/session/ses_a", 503, HISTORY_READ_503),
        get("/api/session/ses_a", 200, SESSION),
        Script::status("POST", "/api/session/ses_a/model", 204),
        Script::json("POST", "/api/session/ses_a/prompt", 200, PROMPT),
        // Keeps the fixture listening until the run has exited.
        Script::status("GET", RESUMED, 204),
    ];
    scripts.extend(turn);
    // How often a run polls before it settles is its own affair.
    for _ in 0..16 {
        scripts.extend([
            get(MESSAGES, 200, DONE).optional(),
            get(PERMISSION, 200, EMPTY).optional(),
            get("/api/session/active", 200, r#"{"data":{}}"#).optional(),
        ]);
    }
    let (endpoint, server) = spawn_server(scripts).await?;
    write_discovery_fixture(root.path(), pid, &endpoint, build)?;

    let started = Instant::now();
    let run = tokio::process::Command::new(env!("CARGO_BIN_EXE_grapt-cli"))
        .args(["run", "--service"])
        .arg(root.path())
        .args([
            "--session",
            "ses_a",
            "--reasoning-effort",
            "low",
            "--jsonl",
            "--auto",
        ])
        .args(["--prompt", "hello"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(90), run).await??;
    let elapsed = started.elapsed();
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(String::from_utf8(output.stdout)?.contains("DONE_OK"));
    finish_fixture(&endpoint).await?;
    Ok((stderr, elapsed, server.await??))
}

/// Six refusals wait 1, 2, 4, 8, 10 and 10 s: past every short budget.
#[tokio::test]
async fn binary_run_outlasts_a_long_busy_spell() -> TestResult {
    let mut turn = vec![Script::sse_chunks_open("/api/event", vec![IDLE.to_owned()])];
    turn.extend((0..6).map(|_| Script::json("GET", MESSAGES, 503, HISTORY_READ_503)));
    let (stderr, elapsed, requests) = run_over("history-read-503-run", turn).await?;
    assert!(stderr.contains("is busy (history-read)"), "{stderr}");
    assert!(!stderr.contains("is not answering"), "{stderr}");
    assert!(elapsed >= Duration::from_secs(36), "{elapsed:?}");
    let sent = |line: &str| requests.iter().filter(|request| *request == line).count();
    assert_eq!(sent("GET /api/session/ses_a"), 2, "{requests:?}");
    assert!(sent(&format!("GET {MESSAGES}")) >= 7, "{requests:?}");
    Ok(())
}

/// A reply whose answer is lost is sent again, and its conflict is the first
/// reply's own work; an event stream refused once is opened again.
#[tokio::test]
async fn binary_run_outlasts_a_lost_reply_and_a_refused_stream() -> TestResult {
    let reply = || {
        Script::json(
            "POST",
            "/api/session/ses_a/permission/per_1/reply",
            409,
            "{}",
        )
    };
    let turn = vec![
        Script::sse("GET", "/api/event", ""),
        Script::json("GET", PERMISSION, 200, PENDING),
        reply().lose_response(),
        reply(),
        Script::json(
            "GET",
            "/api/session/active",
            200,
            r#"{"data":{"ses_a":{"type":"running"}}}"#,
        ),
        Script::status("GET", "/api/event", 503),
        Script::sse_chunks_open("/api/event", vec![IDLE.to_owned()]),
    ];
    let (stderr, _, requests) = run_over("lost-reply-run", turn).await?;
    assert!(stderr.contains("is not answering"), "{stderr}");
    let events = requests.iter().filter(|sent| *sent == "GET /api/event");
    assert_eq!(events.count(), 3, "{requests:?}");
    Ok(())
}

#[tokio::test]
async fn other_503s_and_writes_are_sent_once() -> TestResult {
    let session: grapt_types::SessionId = "ses_a".parse()?;
    for body in [PROVIDER_SETUP_503, ""] {
        let script = Script::json("GET", MESSAGES, 503, body);
        let (endpoint, server) = spawn_server(vec![script]).await?;
        let refused = client(&endpoint)?.messages(&session).await;
        assert!(refused.is_err(), "{body}");
        assert_eq!(server.await??.len(), 1, "{body}");
    }
    // The fixture stops listening after one answer, so a second send would
    // surface as a transport failure in place of the refusal.
    let fork = Script::json("POST", "/api/session/ses_a/fork", 503, HISTORY_READ_503);
    let (endpoint, server) = spawn_server(vec![fork]).await?;
    let refused = client(&endpoint)?.fork_session(&session).await;
    assert!(
        matches!(refused, Err(grapt_cli::ApiClientError::StatusDetail { .. })),
        "{refused:?}"
    );
    assert_eq!(server.await??.len(), 1);
    Ok(())
}
