use super::super::session_state::McpRegistration;
use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A holder that keeps its window until it is aborted.
fn idle(lease: watch::Sender<Lease>, _lent: watch::Receiver<Loans>) -> JoinHandle<()> {
    lease.send_replace(Lease::Held);
    tokio::spawn(async move { lease.closed().await })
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
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_ref = Arc::clone(&accepted);
    let server = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((mut stream, _)) = live.accept().await {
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
            accepted_ref.fetch_add(1, Ordering::SeqCst);
            let header = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n";
            let _ = stream.write_all(header).await;
            open.push(stream);
        }
    });

    let dead_client = ApiClient::loopback_within(
        ClientEndpoint::attributed_loopback(&format!("http://{dead_addr}/"))?,
        None,
        CliLimits::production(),
        Duration::from_secs(5),
        Duration::from_secs(5),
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
                Duration::from_secs(5),
                Duration::from_secs(5),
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
    let registered = Arc::new(RegisteredMcp::default());
    let session = "ses_window_reconnect".parse::<SessionId>()?;
    let mut claim = windows.hold(Arc::clone(&clients), peer.clone(), Arc::default(), &session);
    let settled = tokio::time::timeout(Duration::from_secs(10), claim.settled()).await??;
    assert_eq!(settled, Lease::Held);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // A prompt borrowing the window closes the idle one; returning the loan
    // reopens it on a fresh stream.
    verify_loan(&windows, &session, &mut claim).await?;
    let reopened = tokio::time::timeout(Duration::from_secs(10), claim.settled()).await??;
    assert_eq!(reopened, Lease::Held);
    assert_eq!(accepted.load(Ordering::SeqCst), 2);

    let loan = windows
        .lend(&session)
        .await
        .map_err(|e| e.message)?
        .ok_or("no loan")?;
    windows.release(&session);
    assert!(loan.is_revoked());
    tokio::time::timeout(Duration::from_millis(100), loan.wait_revoked()).await?;
    assert!(matches!(windows.lend(&session).await, Ok(None)));

    let mut claim = windows.hold(clients, peer, Arc::clone(&registered), &session);
    tokio::time::timeout(Duration::from_secs(10), claim.settled()).await??;
    verify_loss_forgets(&registered, &session, &mut claim, || server.abort()).await
}

/// The service forgets a Session's MCP servers with its last window, so a lost
/// one makes the next registration be sent again.
async fn verify_loss_forgets(
    registered: &RegisteredMcp,
    session: &SessionId,
    claim: &mut Claim,
    lose: impl FnOnce(),
) -> TestResult {
    let tools = McpRegistration {
        name: "tools".to_owned(),
        config: serde_json::json!({"type": "local"}),
    };
    assert!(registered.reserve(session, &tools).await);
    assert!(!registered.reserve(session, &tools).await);
    lose();
    let lost = claim
        .lease
        .wait_for(|lease| matches!(lease, Lease::Lost(_)));
    tokio::time::timeout(Duration::from_secs(10), lost).await??;
    assert!(registered.reserve(session, &tools).await);
    Ok(())
}

async fn verify_loan(windows: &Windows, session: &SessionId, claim: &mut Claim) -> TestResult {
    let mut lending = windows
        .lend(session)
        .await
        .map_err(|e| e.message)?
        .ok_or("no window to lend")?;
    assert_eq!(*claim.lease.borrow(), Lease::Lending);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), claim.settled())
            .await
            .is_err()
    );
    lending.confirm_connected();
    assert_eq!(
        tokio::time::timeout(LEND_WAIT, claim.settled()).await??,
        Lease::Borrowed
    );
    lending.mark_disconnected();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), claim.settled())
            .await
            .is_err()
    );
    lending.confirm_connected();
    assert_eq!(
        tokio::time::timeout(LEND_WAIT, claim.settled()).await??,
        Lease::Borrowed
    );
    drop(lending);
    Ok(())
}

#[tokio::test]
async fn a_stuck_idle_window_cannot_be_borrowed() -> TestResult {
    let windows = Windows::default();
    let session = "ses_stuck".parse()?;
    let claim = windows.hold_with(&session, |state, _| {
        state.send_replace(Lease::Held);
        tokio::spawn(async move { state.closed().await })
    });
    assert!(windows.lend(&session).await.is_err());
    assert_eq!(claim.loans.borrow().lent, 0);
    Ok(())
}

#[tokio::test]
async fn publish_refuses_a_window_lost_after_hold_and_release_preserves_other_claims() -> TestResult
{
    let windows = Windows::default();
    let session = "ses_lost_pub".parse()?;
    let (lost_tx, lost_rx) = tokio::sync::oneshot::channel();
    let mut claim1 = windows.hold_with(&session, |state, _| {
        state.send_replace(Lease::Held);
        tokio::spawn(async move {
            let _ = lost_rx.await;
            state.send_replace(Lease::Lost("ended".into()));
            state.closed().await;
        })
    });
    let claim2 = windows.hold_with(&session, |_, _| panic!("second claim must share holder"));
    assert_eq!(claim1.generation, claim2.generation);
    assert!(windows.publish(&session, claim2.generation));
    // Releasing the other claim preserves the published holder.
    assert!(windows
        .release_claim_wait(&session, claim1.generation)
        .await
        .is_none());
    assert!(windows.has_holder(&session));
    let _ = lost_tx.send(());
    tokio::time::timeout(
        LEND_WAIT,
        claim1
            .lease
            .wait_for(|lease| matches!(lease, Lease::Lost(_))),
    )
    .await??;
    // A claim against a holder whose lease became Lost cannot publish.
    let claim3 = windows.hold_with(&session, |_, _| panic!("third claim must share holder"));
    assert!(!windows.publish(&session, claim3.generation));
    windows.release(&session);
    Ok(())
}
