//! Real TLS + HTTP/2 (ALPN `h2`) pooling, blackhole, cancellation, and stream-drop tests.
use super::*;
use crate::fragment::ProviderFailureClass;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io::{ErrorKind, Read, Write};
use std::sync::atomic::AtomicBool;

const CERT: &[u8] = include_bytes!("../../../tests/fixtures/tls/loopback-test-only.der");
const KEY: &[u8] = include_bytes!("../../../tests/fixtures/tls/loopback-test-only-key.pk8");
const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

#[derive(Clone, Copy)]
enum Mode {
    Complete,
    BlackholeHead,
    ResetMidStream,
    StallMidStream,
}

struct Shared {
    cfg: Arc<rustls::ServerConfig>,
    conns: AtomicUsize,
    stop: AtomicBool,
    tx: tokio::sync::mpsc::UnboundedSender<usize>,
}

struct H2Server {
    base: String,
    shared: Arc<Shared>,
    arrived: tokio::sync::mpsc::UnboundedReceiver<usize>,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl Drop for H2Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

impl H2Server {
    fn start(modes: &[Mode]) -> TestResult<Self> {
        let prov = Arc::new(rustls::crypto::ring::default_provider());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY.to_vec()));
        let mut cfg = rustls::ServerConfig::builder_with_provider(prov)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(CERT.to_vec())], key)?;
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        let ln = std::net::TcpListener::bind("127.0.0.1:0")?;
        ln.set_nonblocking(true)?;
        let base = format!("https://{}", ln.local_addr()?);
        let (tx, arrived) = tokio::sync::mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            cfg: Arc::new(cfg),
            conns: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            tx,
        });
        let (st, modes) = (Arc::clone(&shared), modes.to_vec());
        let accept = std::thread::spawn(move || {
            let (mut workers, mut idx) = (Vec::new(), 0usize);
            while !st.stop.load(Ordering::SeqCst) && idx < 8 {
                let Ok((sock, _)) = ln.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let mode = modes.get(idx).copied().unwrap_or(Mode::Complete);
                let (st2, id) = (Arc::clone(&st), idx);
                idx += 1;
                workers.push(std::thread::spawn(move || {
                    let _ = serve_h2(sock, st2, mode, id);
                }));
            }
            workers.into_iter().for_each(|w| drop(w.join()));
        });
        Ok(Self {
            base,
            shared,
            arrived,
            accept: Some(accept),
        })
    }

    fn connections(&self) -> usize {
        self.shared.conns.load(Ordering::SeqCst)
    }
}

fn read_exact_or_stop(r: &mut impl Read, buf: &mut [u8], stop: &AtomicBool) -> Option<()> {
    let mut off = 0;
    while off < buf.len() {
        (!stop.load(Ordering::SeqCst)).then_some(())?;
        match r.read(&mut buf[off..]) {
            Ok(0) => return None,
            Ok(n) => off += n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return None,
        }
    }
    Some(())
}

fn frame(w: &mut impl Write, ty: u8, flags: u8, sid: u32, body: &[u8]) -> Option<()> {
    let mut h = [0, 0, 0, ty, flags, 0, 0, 0, 0];
    h[0..3].copy_from_slice(&u32::try_from(body.len()).ok()?.to_be_bytes()[1..4]);
    h[5..9].copy_from_slice(&(sid & 0x7fff_ffff).to_be_bytes());
    w.write_all(&h).ok()?;
    w.write_all(body).ok()?;
    w.flush().ok()
}

fn serve_h2(sock: std::net::TcpStream, st: Arc<Shared>, mode: Mode, id: usize) -> Option<()> {
    let _ = (
        sock.set_nonblocking(false),
        sock.set_read_timeout(Some(Duration::from_millis(25))),
        sock.set_write_timeout(Some(Duration::from_secs(2))),
    );
    let conn = rustls::ServerConnection::new(Arc::clone(&st.cfg)).ok()?;
    let mut tls = rustls::StreamOwned::new(conn, sock);
    while tls.conn.is_handshaking() {
        (!st.stop.load(Ordering::SeqCst)).then_some(())?;
        match tls.conn.complete_io(&mut tls.sock) {
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return None,
        }
    }
    (tls.conn.alpn_protocol() == Some(b"h2".as_slice())).then_some(())?;
    st.conns.fetch_add(1, Ordering::SeqCst);
    let mut pre = [0_u8; PREFACE.len()];
    read_exact_or_stop(&mut tls, &mut pre, &st.stop)?;
    (pre == PREFACE).then_some(())?;
    frame(&mut tls, 0x04, 0, 0, &[])?;
    let full = sse(&[
        r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        "[DONE]",
    ]);
    let part = sse(&[r#"{"choices":[{"delta":{"content":"partial"}}]}"#]);
    let hdrs = b"\x88\x0f\x10\x11text/event-stream";
    let mut h = [0_u8; 9];
    while read_exact_or_stop(&mut tls, &mut h, &st.stop).is_some() {
        let len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | (h[2] as usize);
        let sid = u32::from_be_bytes([h[5] & 0x7f, h[6], h[7], h[8]]);
        (len <= 65_536).then_some(())?;
        let mut body = vec![0_u8; len];
        read_exact_or_stop(&mut tls, &mut body, &st.stop)?;
        match h[3] {
            0x04 if h[4] & 1 == 0 => frame(&mut tls, 0x04, 1, 0, &[])?,
            0x06 if h[4] & 1 == 0 => frame(&mut tls, 0x06, 1, 0, &body)?,
            0x00 | 0x01 if sid > 0 && h[4] & 1 != 0 => {
                let _ = st.tx.send(id);
                if !matches!(mode, Mode::BlackholeHead) {
                    frame(&mut tls, 0x01, 0x04, sid, hdrs)?;
                    let (end, data) = if matches!(mode, Mode::Complete) {
                        (1, &full)
                    } else {
                        (0, &part)
                    };
                    frame(&mut tls, 0x00, end, sid, data)?;
                    if matches!(mode, Mode::ResetMidStream) {
                        frame(&mut tls, 0x03, 0, sid, &2_u32.to_be_bytes())?;
                    }
                }
            }
            _ => {}
        }
    }
    Some(())
}

fn h2_adapter(response_head: Duration) -> TestResult<ProviderAdapter> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(CERT.to_vec()))?;
    let deadlines = CodexDeadlines::new(Duration::from_secs(2), response_head)?;
    let factory = crate::transport::client::ClientFactory::https();
    Ok(
        ProviderAdapter::new(factory, deadlines, limits(2).active_attempts())
            .with_test_roots(Arc::new(roots)),
    )
}

fn h2_input(server: &H2Server, id: &str) -> TestResult<AttemptInput> {
    let fam = ProtocolFamily::OpenAiCompatible;
    let endpoint = crate::EndpointConfig::new()
        .with_attempt_override(&server.base)
        .resolve(fam)?
        .bind(fam, route());
    let attempt = grapt_types::PhysicalAttemptId::new(id).ok_or("attempt id")?;
    let lease = lease(CredentialPlacement::BearerAuthorization);
    Ok(AttemptInput {
        attempt,
        endpoint,
        lease,
        request: compat_request(),
        user_agent: "grapt-h2/0.1".into(),
    })
}

async fn check(a: &ProviderAdapter, s: &H2Server, id: &str, ok: bool) -> TestResult {
    let frags = drain(a.open(h2_input(s, id)?).await?).await;
    if ok {
        assert_eq!(
            (text_of(&frags).as_str(), finish_of(&frags)),
            ("ok", Some(FinishReason::Stop))
        );
    } else {
        let is_t = matches!(
            frags.last(),
            Some(AttemptFragment::ProviderFailure {
                class: ProviderFailureClass::Transport,
                ..
            })
        );
        assert!(is_t, "{frags:?}");
    }
    Ok(())
}

#[tokio::test]
async fn h2_response_head_timeout_invalidates_poisoned_connection() -> TestResult {
    let server = H2Server::start(&[Mode::BlackholeHead, Mode::Complete])?;
    let adapter = h2_adapter(Duration::from_millis(200))?;
    check(&adapter, &server, "h2_timeout_1", false).await?;
    check(&adapter, &server, "h2_timeout_2", true).await?;
    assert_eq!(server.connections(), 2);
    Ok(())
}

#[tokio::test]
async fn h2_cancelled_send_future_invalidates_poisoned_connection() -> TestResult {
    let mut server = H2Server::start(&[Mode::BlackholeHead, Mode::Complete])?;
    let adapter = h2_adapter(Duration::from_secs(5))?;
    {
        let mut send_fut = Box::pin(adapter.open(h2_input(&server, "h2_cancel_1")?));
        let seen = tokio::select! {
            _ = &mut send_fut => return Err("blackholed send resolved unexpectedly".into()),
            seen = tokio::time::timeout(Duration::from_secs(3), server.arrived.recv()) => seen?,
        };
        assert_eq!(seen, Some(0));
    }
    check(&adapter, &server, "h2_cancel_2", true).await?;
    assert_eq!(server.connections(), 2);
    Ok(())
}

#[tokio::test]
async fn h2_stream_failures_and_drops_invalidate_while_healthy_streams_reuse() -> TestResult {
    let reset_srv = H2Server::start(&[Mode::ResetMidStream, Mode::Complete])?;
    let adapter = h2_adapter(Duration::from_secs(2))?;
    check(&adapter, &reset_srv, "h2_rst_1", false).await?;
    check(&adapter, &reset_srv, "h2_rst_2", true).await?;
    assert_eq!(reset_srv.connections(), 2);

    let stall_srv = H2Server::start(&[Mode::StallMidStream, Mode::Complete])?;
    let adapter = h2_adapter(Duration::from_secs(2))?;
    let ProviderOpen::Streaming(mut s) = adapter.open(h2_input(&stall_srv, "h2_stall_1")?).await?
    else {
        return Err("expected live stream".into());
    };
    let head = [s.next_fragment().await, s.next_fragment().await];
    assert!(matches!(
        head,
        [
            Some(AttemptFragment::AttemptOpened),
            Some(AttemptFragment::TextOpened { .. })
        ]
    ));
    let d = tokio::time::timeout(Duration::from_secs(2), s.next_fragment()).await?;
    assert!(matches!(d, Some(AttemptFragment::TextDelta { ref text, .. }) if text == "partial"));
    drop(s);
    check(&adapter, &stall_srv, "h2_stall_2", true).await?;
    assert_eq!(stall_srv.connections(), 2);

    let reuse_srv = H2Server::start(&[Mode::Complete])?;
    let adapter = h2_adapter(Duration::from_secs(2))?;
    check(&adapter, &reuse_srv, "h2_reuse_1", true).await?;
    check(&adapter, &reuse_srv, "h2_reuse_2", true).await?;
    assert_eq!(reuse_srv.connections(), 1);
    Ok(())
}

#[test]
fn scoped_clients_generation_guard_does_not_evict_newer_generation() -> TestResult {
    let f = crate::transport::client::ClientFactory::loopback();
    let clients = crate::transport::client_pool::ScopedClients::new(f, deadlines());
    let lease = lease(CredentialPlacement::BearerAuthorization);
    let base = crate::route::LoopbackBase::parse("http://127.0.0.1:9")?;
    let ep = ProviderEndpoint::loopback(&base, ProtocolFamily::OpenAiCompatible, route());
    let g1 = clients.for_attempt(&lease, &ep)?.generation;
    let stale_guard = clients.guard(g1);
    clients.invalidate_generation(g1);
    let g2 = clients.for_attempt(&lease, &ep)?.generation;
    assert!(g2 > g1);
    drop(stale_guard);
    assert_eq!(clients.for_attempt(&lease, &ep)?.generation, g2);
    clients.invalidate_generation(g2);
    assert!(clients.for_attempt(&lease, &ep)?.generation > g2);
    Ok(())
}
