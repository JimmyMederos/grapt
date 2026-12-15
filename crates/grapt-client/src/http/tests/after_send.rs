//! The transport tells a reply lost after the request was sent apart from a
//! request that never left.

use super::*;
use std::net::TcpListener;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Server = std::thread::JoinHandle<Result<(), String>>;

fn serve_once(reply: &'static [u8]) -> TestResult<(SocketAddr, Server)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let handle = std::thread::spawn(move || -> Result<(), String> {
        let (mut s, _) = listener.accept().map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        let (mut req, mut buf) = (Vec::new(), [0u8; 1_024]);
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = s.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 || req.len() + n > 64 * 1_024 {
                return Err("header incomplete".into());
            }
            req.extend_from_slice(&buf[..n]);
        }
        if !reply.is_empty() {
            s.write_all(reply).map_err(|e| e.to_string())?;
        }
        Ok(())
    });
    Ok((addr, handle))
}

#[test]
fn a_reply_lost_after_the_request_was_sent_is_told_apart_from_a_failed_send() -> TestResult {
    let cred = BasicCredential::new("user", "secret")?;
    let call = |at| {
        HttpConnection::attach(at, cred.clone(), Bounds::PRODUCTION).exchange(
            Method::Get,
            "/api/session",
            &[],
            None,
            1_024,
            READ_TIMEOUT,
        )
    };
    let (at, server) = serve_once(b"")?;
    assert!(matches!(call(at), Err(TransportError::AfterSend { .. })));
    server.join().map_err(|_| "server panicked")??;
    let closed = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    assert!(matches!(call(closed), Err(TransportError::Io { .. })));
    Ok(())
}

#[cfg(feature = "async-http")]
#[tokio::test]
async fn async_reply_post_send_http_and_non_2xx_coalesced_chunk() -> TestResult {
    use crate::contract::{CatalogOperation, Operation};
    let req = WireRequest::new(
        Operation::Catalog(CatalogOperation::ProjectCurrent),
        None,
        None,
    )?;
    let path = req.target();
    let target = || RequestTarget {
        target: &path,
        name: "t".into(),
        headers: &[],
        accept: "application/json",
        allowance: ReplyAllowance::Total(Duration::from_secs(2)),
    };
    let open = |raw: &'static [u8]| {
        let req = &req;
        async move {
            let (addr, h) = serve_once(raw)?;
            let res = Endpoint::new(addr, None).open(req, target()).await;
            h.join().map_err(|_| "server panicked")??;
            Ok::<_, Box<dyn std::error::Error>>(res)
        }
    };
    let bad = open(b"NOTHTTP\r\n\r\n").await?.err().ok_or("err")?;
    assert!(matches!(bad.error(), TransportError::AfterSendHttp(_)) && bad.error().is_after_send());
    let (head, mut reply) =
        open(b"HTTP/1.1 503 x\r\nTransfer-Encoding: chunked\r\n\r\nZZZ\r\n").await??;
    assert_eq!(head.status, 503);
    let err = reply.chunk().await.err().ok_or("framing")?;
    assert!(matches!(err.error(), TransportError::AfterSendFraming(_)));
    Ok(())
}
