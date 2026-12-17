use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A holder that keeps its window until it is aborted.
fn idle(_lease: watch::Sender<Lease>) -> JoinHandle<()> {
    tokio::spawn(std::future::pending())
}

fn held(windows: &Windows, session: &SessionId) -> bool {
    windows
        .lock()
        .by_session
        .get(session)
        .is_some_and(|holder| !holder.task.is_finished())
}

#[tokio::test]
async fn a_failed_attach_never_releases_a_window_a_later_attach_installed() -> TestResult {
    let (windows, session) = (Windows::default(), "ses_window".parse::<SessionId>()?);
    let stale = windows.hold_with(&session, idle);
    windows.release(&session);
    let live = windows.hold_with(&session, idle);
    windows.release_claim(&session, stale.generation);
    assert!(windows.publish(&session, live.generation));
    Ok(())
}

#[tokio::test]
async fn an_attach_whose_window_was_closed_finds_nothing_to_publish() -> TestResult {
    let (windows, session) = (Windows::default(), "ses_window".parse::<SessionId>()?);
    let closed = windows.hold_with(&session, idle);
    windows.release(&session);
    let reattached = windows.hold_with(&session, idle);
    assert!(!windows.publish(&session, closed.generation));
    assert!(windows.publish(&session, reattached.generation));
    Ok(())
}

#[tokio::test]
async fn a_failed_attach_keeps_a_window_another_attach_shares() -> TestResult {
    let (windows, session) = (Windows::default(), "ses_window".parse::<SessionId>()?);
    let (first, second) = (
        windows.hold_with(&session, idle),
        windows.hold_with(&session, idle),
    );
    assert_eq!(first.generation, second.generation);
    windows.release_claim(&session, first.generation);
    assert!(
        held(&windows, &session),
        "released while another attach waited"
    );
    windows.release_claim(&session, second.generation);
    assert!(!held(&windows, &session), "kept after every attach failed");
    let (first, second) = (
        windows.hold_with(&session, idle),
        windows.hold_with(&session, idle),
    );
    assert!(windows.publish(&session, second.generation));
    windows.release_claim(&session, first.generation);
    assert!(
        held(&windows, &session),
        "released under a published Session"
    );
    Ok(())
}

#[tokio::test]
async fn window_hold_reconnects_through_client_slot_after_connect_refusal() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use crate::acp::client_slot::{ClientSlot, ReconnectPolicy, Reconnector};
    use crate::acp::peer::Peer;
    use crate::{ApiClient, CliLimits, ClientEndpoint, CommandFailure, ExitClass};

    let dead = TcpListener::bind("127.0.0.1:0").await?;
    let dead_addr = dead.local_addr()?;
    drop(dead);

    let live = TcpListener::bind("127.0.0.1:0").await?;
    let live_addr = live.local_addr()?;
    let server = tokio::spawn(async move {
        let Ok((mut stream, _)) = live.accept().await else {
            return;
        };
        let mut buf = [0_u8; 2048];
        let mut read = 0usize;
        while read < buf.len() {
            let Ok(n) = stream.read(&mut buf[read..]).await else {
                return;
            };
            if n == 0 {
                return;
            }
            read += n;
            if buf[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let header =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n";
        let _ = stream.write_all(header).await;
        std::future::pending::<()>().await;
    });

    let dead_client = ApiClient::loopback_within(
        ClientEndpoint::attributed_loopback(&format!("http://{dead_addr}/"))?,
        None,
        CliLimits::production(),
        Duration::from_secs(2),
        Duration::from_secs(2),
    )?;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let reconnect: Reconnector = Arc::new(move || {
        let calls = Arc::clone(&calls_ref);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let endpoint = ClientEndpoint::attributed_loopback(&format!("http://{live_addr}/"))
                .map_err(|err| CommandFailure::caused_by(ExitClass::Protocol, err))?;
            ApiClient::loopback_within(
                endpoint,
                None,
                CliLimits::production(),
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
            .map_err(|err| CommandFailure::caused_by(ExitClass::Protocol, err))
        })
    });

    let clients = Arc::new(ClientSlot::new(
        dead_client,
        Some(ReconnectPolicy::discover_only(reconnect)),
    ));
    let (tx, _rx) = mpsc::channel(8);
    let peer = Peer::new(tx, 65_536);
    let windows = Windows::default();
    let session = "ses_window_reconnect".parse::<SessionId>()?;
    let mut claim = windows.hold(clients, peer, &session);
    let settled = tokio::time::timeout(
        Duration::from_secs(5),
        claim.lease.wait_for(|lease| *lease != Lease::Opening),
    )
    .await??;
    assert_eq!(*settled, Lease::Held);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    windows.release(&session);
    server.abort();
    Ok(())
}
