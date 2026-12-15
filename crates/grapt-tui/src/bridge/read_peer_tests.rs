//! A periodic read or a command sends nothing on an attachment already
//! revoked; a command's answer that crosses a revocation comes back as
//! given, for its caller to fence, where a read's is refused.
use super::*;
use grapt_client::{BasicCredential, HttpConnection};
use std::net::TcpListener;
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[test]
fn a_read_on_a_refused_attachment_never_reaches_the_service() -> Result {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let rpc = HttpConnection::attach(
        listener.local_addr()?,
        BasicCredential::new("fixture", "local-only")?,
        Bounds::PRODUCTION,
    );
    let mut bridge = Bridge::test_rpc(rpc);
    bridge.fence.store(true, Ordering::Release);
    // The read was queued before the service was refused.
    let peer = bridge.read_peer()?;
    bridge.refuse_stream("session snapshots");
    let request = WireRequest::new(
        grapt_client::contract::Operation::Permission(
            grapt_client::contract::PermissionOperation::RequestList,
        ),
        None,
        None,
    )?;
    assert!(peer.call(&request).is_err());
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "a request reached the refused service"
    );
    Ok(())
}

fn fixture() -> Result<(TcpListener, Bridge)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let rpc = HttpConnection::attach(
        listener.local_addr()?,
        BasicCredential::new("fixture", "local-only")?,
        Bounds::PRODUCTION,
    );
    let bridge = Bridge::test_rpc(rpc);
    bridge.fence.store(true, Ordering::Release);
    Ok((listener, bridge))
}

fn list() -> Result<WireRequest> {
    Ok(WireRequest::new(
        grapt_client::contract::Operation::Permission(
            grapt_client::contract::PermissionOperation::RequestList,
        ),
        None,
        None,
    )?)
}

#[test]
fn a_command_on_a_revoked_attachment_never_reaches_the_service() -> Result {
    let (listener, mut bridge) = fixture()?;
    listener.set_nonblocking(true)?;
    let peer = bridge.read_peer()?;
    bridge.refuse_stream("session snapshots");
    assert!(peer.send(&list()?).is_err());
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "a command reached the refused service"
    );
    Ok(())
}

/// Serve one request: revoke `fence` once it has arrived, then answer 200.
fn answer_after_revoking(
    listener: TcpListener,
    fence: Arc<AtomicBool>,
) -> std::thread::JoinHandle<std::io::Result<()>> {
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut socket, _) = listener.accept()?;
        let mut seen = Vec::new();
        let mut buffer = [0u8; 4096];
        while !seen.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            seen.extend_from_slice(&buffer[..read]);
        }
        fence.store(false, Ordering::Release);
        socket.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
        )
    })
}

#[test]
fn an_answer_crossing_a_revocation_reaches_a_command_but_not_a_read() -> Result {
    let (listener, bridge) = fixture()?;
    let peer = bridge.read_peer()?;
    let server = answer_after_revoking(listener, peer.attachment());
    let answer = peer.send(&list()?);
    server.join().map_err(|_| "server thread")??;
    assert!(
        matches!(&answer, Ok(response) if response.status == 200),
        "{answer:?}"
    );

    let (listener, bridge) = fixture()?;
    let peer = bridge.read_peer()?;
    let server = answer_after_revoking(listener, peer.attachment());
    let answer = peer.call(&list()?);
    server.join().map_err(|_| "server thread")??;
    assert!(
        answer.is_err(),
        "a read trusted a revoked answer: {answer:?}"
    );
    Ok(())
}
