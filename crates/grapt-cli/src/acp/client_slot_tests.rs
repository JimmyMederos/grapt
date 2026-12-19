use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use grapt_client::api::route;
use grapt_client::contract::{Operation, SessionOperation};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::{is_connect_refused, ClientSlot, ReconnectPolicy, Reconnector};
use crate::acp::AcpService;
use crate::{ApiClient, ApiClientError, CliLimits, ClientEndpoint, CommandFailure, ExitClass};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn loopback_client(addr: std::net::SocketAddr) -> Result<ApiClient, Box<dyn std::error::Error>> {
    let endpoint = ClientEndpoint::attributed_loopback(&format!("http://{addr}/"))?;
    Ok(ApiClient::loopback_within(
        endpoint,
        None,
        CliLimits::production(),
        Duration::from_secs(5),
        Duration::from_secs(5),
    )?)
}

async fn closed_loopback_addr() -> Result<std::net::SocketAddr, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    drop(listener);
    Ok(addr)
}

fn spawn_static_http(
    listener: TcpListener,
    status: &'static str,
    body: &'static str,
    max_requests: usize,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        for _ in 0..max_requests {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buffer = [0_u8; 4096];
                let mut read = 0usize;
                while read < buffer.len() {
                    let Ok(n) = stream.read(&mut buffer[read..]).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    read += n;
                    if buffer[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    })
}

#[tokio::test]
async fn reconnects_once_across_concurrent_callers_after_connect_refusal() -> TestResult {
    let dead_addr = closed_loopback_addr().await?;
    let live = TcpListener::bind("127.0.0.1:0").await?;
    let live_addr = live.local_addr()?;
    let server = spawn_static_http(live, "200 OK", r#"{"ok":true}"#, 8);

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let reconnect: Reconnector = Arc::new(move || {
        let calls = Arc::clone(&calls_ref);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(25)).await;
            loopback_client(live_addr).map_err(|err| {
                CommandFailure::new(ExitClass::Protocol, format!("client build failed: {err}"))
            })
        })
    });

    let slot = Arc::new(ClientSlot::new(
        loopback_client(dead_addr)?,
        Some(ReconnectPolicy::discover_only(reconnect)),
    ));
    let request = route::to(Operation::Session(SessionOperation::List), None)?;

    let mut handles = Vec::new();
    for _ in 0..5 {
        let slot = Arc::clone(&slot);
        let request = request.clone();
        handles.push(tokio::spawn(async move { slot.get_value(&request).await }));
    }
    for handle in handles {
        let value = handle.await??;
        assert_eq!(value, json!({"ok": true}));
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "concurrent connect refusals must share a single reconnect"
    );

    let follow_up = slot.get_value(&request).await?;
    assert_eq!(follow_up, json!({"ok": true}));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    server.abort();
    Ok(())
}

#[tokio::test]
async fn does_not_retry_on_http_500_or_non_connect_errors() -> TestResult {
    let live = TcpListener::bind("127.0.0.1:0").await?;
    let live_addr = live.local_addr()?;
    let server = spawn_static_http(live, "500 Internal Server Error", r#"{"error":"boom"}"#, 2);

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let reconnect: Reconnector = Arc::new(move || {
        let calls = Arc::clone(&calls_ref);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(CommandFailure::new(
                ExitClass::Remote,
                "must not reconnect on HTTP 500".to_owned(),
            ))
        })
    });

    let slot = ClientSlot::new(
        loopback_client(live_addr)?,
        Some(ReconnectPolicy::discover_only(reconnect)),
    );
    let request = route::to(Operation::Session(SessionOperation::List), None)?;
    let error = slot
        .get_value(&request)
        .await
        .err()
        .ok_or("HTTP 500 must fail")?;
    assert!(
        matches!(
            error,
            ApiClientError::Status(_) | ApiClientError::StatusDetail { .. }
        ),
        "unexpected error variant: {error:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    server.abort();
    Ok(())
}

#[tokio::test]
async fn returns_connect_error_when_no_reconnector_is_configured() -> TestResult {
    let dead_addr = closed_loopback_addr().await?;
    let slot = ClientSlot::new(loopback_client(dead_addr)?, None);
    let request = route::to(Operation::Session(SessionOperation::List), None)?;
    let error = slot
        .get_value(&request)
        .await
        .err()
        .ok_or("closed port must fail")?;
    assert!(
        is_connect_refused(&error),
        "expected connect error: {error:?}"
    );
    Ok(())
}

#[tokio::test]
async fn acp_service_transparently_reconnects_on_session_list() -> TestResult {
    let dead_addr = closed_loopback_addr().await?;
    let live = TcpListener::bind("127.0.0.1:0").await?;
    let live_addr = live.local_addr()?;
    let server = spawn_static_http(live, "200 OK", r#"{"data":[]}"#, 2);

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let reconnect: Reconnector = Arc::new(move || {
        let calls = Arc::clone(&calls_ref);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            loopback_client(live_addr).map_err(|err| {
                CommandFailure::new(ExitClass::Protocol, format!("client build failed: {err}"))
            })
        })
    });

    let service = AcpService::new(
        loopback_client(dead_addr)?,
        4,
        Some(ReconnectPolicy::discover_only(reconnect)),
    );
    let listed = service
        .list_sessions(json!({}))
        .await
        .map_err(|fault| fault.message)?;
    assert_eq!(listed, json!({"sessions": []}));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    server.abort();
    Ok(())
}

#[tokio::test]
async fn failed_reconnect_respects_failure_cooldown_instead_of_stampeding() -> TestResult {
    let dead_addr = closed_loopback_addr().await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let reconnect: Reconnector = Arc::new(move || {
        let calls = Arc::clone(&calls_ref);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(CommandFailure::new(
                ExitClass::Discovery,
                "service still down".to_owned(),
            ))
        })
    });

    let slot = ClientSlot::new(
        loopback_client(dead_addr)?,
        Some(ReconnectPolicy::discover_only(reconnect)),
    );
    let request = route::to(Operation::Session(SessionOperation::List), None)?;
    assert!(slot.get_value(&request).await.is_err());
    assert!(slot.get_value(&request).await.is_err());
    assert!(slot.get_value(&request).await.is_err());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "repeated connect refusals inside the cooldown window must not stampede reconnects"
    );
    Ok(())
}

#[tokio::test]
async fn passive_session_window_never_invokes_restart_reconnector() -> TestResult {
    let dead_addr = closed_loopback_addr().await?;
    let restart_calls = Arc::new(AtomicUsize::new(0));
    let restart_ref = Arc::clone(&restart_calls);
    let ensure_running: Reconnector = Arc::new(move || {
        let calls = Arc::clone(&restart_ref);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(CommandFailure::new(
                ExitClass::Child,
                "must not restart during passive window renewal".to_owned(),
            ))
        })
    });
    let discover_calls = Arc::new(AtomicUsize::new(0));
    let discover_ref = Arc::clone(&discover_calls);
    let discover_only: Reconnector = Arc::new(move || {
        let calls = Arc::clone(&discover_ref);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(CommandFailure::new(
                ExitClass::Discovery,
                "no running service".to_owned(),
            ))
        })
    });

    let slot = ClientSlot::new(
        loopback_client(dead_addr)?,
        Some(ReconnectPolicy::with_restart(ensure_running, discover_only)),
    );
    let session: grapt_types::SessionId = "ses_passive_window".parse()?;
    assert!(slot.session_window(&session).await.is_err());
    assert_eq!(discover_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        restart_calls.load(Ordering::SeqCst),
        0,
        "background window renewal must never restart a stopped service"
    );
    Ok(())
}

#[tokio::test]
async fn explicit_request_restarts_service_even_after_passive_window_discovery_failed() -> TestResult
{
    let dead_addr = closed_loopback_addr().await?;
    let live = TcpListener::bind("127.0.0.1:0").await?;
    let live_addr = live.local_addr()?;
    let server = spawn_static_http(live, "200 OK", r#"{"ok":true}"#, 2);

    let discover_calls = Arc::new(AtomicUsize::new(0));
    let discover_ref = Arc::clone(&discover_calls);
    let discover_only: Reconnector = Arc::new(move || {
        let calls = Arc::clone(&discover_ref);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(CommandFailure::new(
                ExitClass::Discovery,
                "no running service".to_owned(),
            ))
        })
    });

    let restart_calls = Arc::new(AtomicUsize::new(0));
    let restart_ref = Arc::clone(&restart_calls);
    let ensure_running: Reconnector = Arc::new(move || {
        let calls = Arc::clone(&restart_ref);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            loopback_client(live_addr).map_err(|err| {
                CommandFailure::new(ExitClass::Protocol, format!("client build failed: {err}"))
            })
        })
    });

    let slot = ClientSlot::new(
        loopback_client(dead_addr)?,
        Some(ReconnectPolicy::with_restart(ensure_running, discover_only)),
    );
    let session: grapt_types::SessionId = "ses_passive_then_active".parse()?;
    assert!(slot.session_window(&session).await.is_err());
    assert_eq!(discover_calls.load(Ordering::SeqCst), 1);
    assert_eq!(restart_calls.load(Ordering::SeqCst), 0);

    let request = route::to(Operation::Session(SessionOperation::List), None)?;
    let value = slot.get_value(&request).await?;
    assert_eq!(value, json!({"ok": true}));
    assert_eq!(
        restart_calls.load(Ordering::SeqCst),
        1,
        "a failed passive window discovery must not suppress an explicit user restart"
    );

    server.abort();
    Ok(())
}
