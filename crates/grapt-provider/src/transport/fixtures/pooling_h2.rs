//! Real TLS + HTTP/2 (ALPN `h2`) pooling, blackhole, cancellation, and stream-drop tests.
use super::*;
use crate::fragment::ProviderFailureClass::{self, InvalidRequest, ProviderInternal, Transport};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
use std::io::{Read, Write};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::SeqCst;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

const CERT: &[u8] = include_bytes!("../../../tests/fixtures/tls/loopback-test-only.der");
const KEY: &[u8] = include_bytes!("../../../tests/fixtures/tls/loopback-test-only-key.pk8");
const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

type SrvCfg = Arc<rustls::ServerConfig>;
type State = Arc<(SrvCfg, AtomicUsize, AtomicBool, UnboundedSender<usize>)>;

#[derive(Clone, Copy)]
enum Mode {
    Ok,
    HeadHang,
    StreamRst,
    StreamHang,
    Err503Rst,
    Err400Big,
}

struct H2Server {
    base: String,
    st: State,
    arrived: UnboundedReceiver<usize>,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl Drop for H2Server {
    fn drop(&mut self) {
        self.st.2.store(true, SeqCst);
        let _ = self.accept.take().map(std::thread::JoinHandle::join);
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
        let (tx, arrived) = unbounded_channel();
        let st: State = Arc::new((Arc::new(cfg), 0.into(), false.into(), tx));
        let (st2, modes) = (Arc::clone(&st), modes.to_vec());
        let accept = std::thread::spawn(move || {
            let (mut workers, mut idx) = (Vec::new(), 0usize);
            while !st2.2.load(SeqCst) && idx < 8 {
                let Ok((sock, _)) = ln.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let (m, s) = (
                    modes.get(idx).copied().unwrap_or(Mode::Ok),
                    Arc::clone(&st2),
                );
                let id = idx;
                idx += 1;
                workers.push(std::thread::spawn(move || _ = serve_h2(sock, s, m, id)));
            }
            workers.into_iter().for_each(|w| drop(w.join()));
        });
        Ok(Self {
            base,
            st,
            arrived,
            accept: Some(accept),
        })
    }

    fn conns(&self) -> usize {
        self.st.1.load(SeqCst)
    }
}

fn read_exact_or_stop(r: &mut impl Read, buf: &mut [u8], stop: &AtomicBool) -> Option<()> {
    let mut off = 0;
    while off < buf.len() {
        (!stop.load(SeqCst)).then_some(())?;
        match r.read(&mut buf[off..]) {
            Ok(0) => return None,
            Ok(n) => off += n,
            Err(e) if matches!(e.kind(), WouldBlock | TimedOut | Interrupted) => {}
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

fn serve_h2(sock: std::net::TcpStream, st: State, mode: Mode, id: usize) -> Option<()> {
    let _ = sock.set_nonblocking(false);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(25)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
    let conn = rustls::ServerConnection::new(Arc::clone(&st.0)).ok()?;
    let mut tls = rustls::StreamOwned::new(conn, sock);
    while tls.conn.is_handshaking() {
        (!st.2.load(SeqCst)).then_some(())?;
        match tls.conn.complete_io(&mut tls.sock) {
            Ok(_) => {}
            Err(e) if matches!(e.kind(), WouldBlock | TimedOut | Interrupted) => {}
            Err(_) => return None,
        }
    }
    (tls.conn.alpn_protocol() == Some(b"h2".as_slice())).then_some(())?;
    st.1.fetch_add(1, SeqCst);
    let mut pre = [0_u8; PREFACE.len()];
    read_exact_or_stop(&mut tls, &mut pre, &st.2)?;
    (pre == PREFACE).then_some(())?;
    frame(&mut tls, 0x04, 0, 0, &[])?;
    let full = sse(&[
        r#"{"choices":[{"delta":{"content":"ok"}}]}"#,
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        "[DONE]",
    ]);
    let part = sse(&[r#"{"choices":[{"delta":{"content":"partial"}}]}"#]);
    let mut h = [0_u8; 9];
    while read_exact_or_stop(&mut tls, &mut h, &st.2).is_some() {
        let len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | (h[2] as usize);
        let sid = u32::from_be_bytes([h[5] & 0x7f, h[6], h[7], h[8]]);
        (len <= 65_536).then_some(())?;
        let mut body = vec![0_u8; len];
        read_exact_or_stop(&mut tls, &mut body, &st.2)?;
        match h[3] {
            0x04 if h[4] & 1 == 0 => frame(&mut tls, 0x04, 1, 0, &[])?,
            0x06 if h[4] & 1 == 0 => frame(&mut tls, 0x06, 1, 0, &body)?,
            0x00 | 0x01 if sid > 0 && h[4] & 1 != 0 => {
                let _ = st.3.send(id);
                if !matches!(mode, Mode::HeadHang) {
                    let hdrs: &[u8] = match mode {
                        Mode::Err503Rst => b"\x08\x03503",
                        Mode::Err400Big => b"\x08\x03400",
                        _ => b"\x88\x0f\x10\x11text/event-stream",
                    };
                    frame(&mut tls, 0x01, 4, sid, hdrs)?;
                    let big = vec![b'x'; crate::error_mask::MAX_ERROR_BYTES];
                    let (end, data) = match mode {
                        Mode::Ok => (1, full.as_slice()),
                        Mode::Err400Big => (0, big.as_slice()),
                        _ => (0, part.as_slice()),
                    };
                    frame(&mut tls, 0x00, end, sid, data)?;
                    if matches!(mode, Mode::Err400Big) {
                        frame(&mut tls, 0x00, 1, sid, b"x")?;
                    } else if matches!(mode, Mode::StreamRst | Mode::Err503Rst) {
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
    let d = CodexDeadlines::new(Duration::from_secs(2), response_head)?;
    let f = crate::transport::client::ClientFactory::https();
    Ok(ProviderAdapter::new(f, d, limits(2).active_attempts()).with_test_roots(Arc::new(roots)))
}

fn h2_input(server: &H2Server, id: &str) -> TestResult<AttemptInput> {
    let fam = ProtocolFamily::OpenAiCompatible;
    let mut inp = input(id, "http://127.0.0.1:9", fam, compat_request());
    inp.endpoint = crate::EndpointConfig::new()
        .with_attempt_override(&server.base)
        .resolve(fam)?
        .bind(fam, route());
    Ok(inp)
}

type WantErr = Option<(&'static str, ProviderFailureClass)>;

async fn check(a: &ProviderAdapter, s: &H2Server, id: &str, err: WantErr) -> TestResult {
    let f = drain(a.open(h2_input(s, id)?).await?).await;
    if let Some((txt, want)) = err {
        assert_eq!(text_of(&f), txt);
        assert!(
            matches!(f.last(), Some(AttemptFragment::ProviderFailure { class, .. }) if *class == want)
        );
    } else {
        assert_eq!(text_of(&f), "ok");
        assert_eq!(finish_of(&f), Some(FinishReason::Stop));
    }
    Ok(())
}

#[tokio::test]
async fn h2_blackhole_head_timeout_and_cancelled_send_invalidate_connection() -> TestResult {
    let mut srv = H2Server::start(&[Mode::HeadHang, Mode::Ok])?;
    let a = h2_adapter(Duration::from_millis(500))?;
    check(&a, &srv, "h2_timeout_1", Some(("", Transport))).await?;
    assert_eq!(srv.arrived.try_recv().ok(), Some(0));
    check(&a, &srv, "h2_timeout_2", None).await?;
    assert_eq!(srv.conns(), 2);

    let mut srv = H2Server::start(&[Mode::HeadHang, Mode::Ok])?;
    let a = h2_adapter(Duration::from_secs(5))?;
    {
        let mut fut = Box::pin(a.open(h2_input(&srv, "h2_cancel_1")?));
        let seen = tokio::select! {
            _ = &mut fut => return Err("blackholed send resolved unexpectedly".into()),
            seen = tokio::time::timeout(Duration::from_secs(3), srv.arrived.recv()) => seen?,
        };
        assert_eq!(seen, Some(0));
    }
    check(&a, &srv, "h2_cancel_2", None).await?;
    assert_eq!(srv.conns(), 2);
    Ok(())
}

#[tokio::test]
async fn h2_stream_failures_and_drops_invalidate_while_healthy_streams_reuse() -> TestResult {
    let a = h2_adapter(Duration::from_secs(2))?;
    let internal = ProviderInternal { retry_after: None };
    for (m, p, txt, cls) in [
        (Mode::StreamRst, "rst", "partial", Transport),
        (Mode::Err503Rst, "503", "", internal),
        (Mode::Err400Big, "400", "", InvalidRequest),
    ] {
        let srv = H2Server::start(&[m, Mode::Ok])?;
        check(&a, &srv, &format!("h2_{p}_1"), Some((txt, cls))).await?;
        check(&a, &srv, &format!("h2_{p}_2"), None).await?;
        assert_eq!(srv.conns(), 2);
    }

    let stall = H2Server::start(&[Mode::StreamHang, Mode::Ok])?;
    let ProviderOpen::Streaming(mut s) = a.open(h2_input(&stall, "h2_stall_1")?).await? else {
        return Err("expected live stream".into());
    };
    let mut got = String::new();
    while let Some(f) = tokio::time::timeout(Duration::from_secs(2), s.next_fragment()).await? {
        if let AttemptFragment::TextDelta { text, .. } = f {
            got = text;
            break;
        }
    }
    assert_eq!(got, "partial");
    drop(s);
    check(&a, &stall, "h2_stall_2", None).await?;
    assert_eq!(stall.conns(), 2);

    let reuse = H2Server::start(&[Mode::Ok])?;
    check(&a, &reuse, "h2_reuse_1", None).await?;
    check(&a, &reuse, "h2_reuse_2", None).await?;
    assert_eq!(reuse.conns(), 1);
    Ok(())
}

#[test]
fn scoped_clients_generation_guard_does_not_evict_newer_generation() -> TestResult {
    let f = crate::transport::client::ClientFactory::loopback();
    let clients = crate::transport::client_pool::ScopedClients::new(f, deadlines());
    let inp = input(
        "g",
        "http://127.0.0.1:9",
        ProtocolFamily::OpenAiCompatible,
        compat_request(),
    );
    let next = || clients.for_attempt(&inp.lease, &inp.endpoint);
    let g1 = next()?.generation;
    let stale_guard = clients.guard(g1);
    clients.invalidate_generation(g1);
    let g2 = next()?.generation;
    assert!(g2 > g1);
    drop(stale_guard);
    assert_eq!(next()?.generation, g2);
    clients.invalidate_generation(g2);
    assert!(next()?.generation > g2);
    Ok(())
}
