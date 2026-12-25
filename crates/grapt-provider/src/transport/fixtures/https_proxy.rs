//! Real-wire HTTP/HTTPS CONNECT proxy, validation, redaction, and TLS witnesses.

use super::*;
use crate::fragment::ProviderFailureClass;
use crate::{
    AttemptOpener, EndpointConfig, HttpsProxy, HttpsProxyError as E, MAX_HTTPS_PROXY_BYTES,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener as StdListener, TcpStream as StdStream};

const PROVIDER_CERT: &[u8] = include_bytes!("../../../tests/fixtures/tls/provider-test-only.der");
const LB_CERT: &[u8] = include_bytes!("../../../tests/fixtures/tls/loopback-test-only.der");
const KEY: &[u8] = include_bytes!("../../../tests/fixtures/tls/loopback-test-only-key.pk8");
const BASIC: &str = "Basic cHJveHktdXNlcjpzdXBlci1zZWNyZXQtcHJveHktcGFzc3dvcmQtOTg3Ng==";
const BASIC_ENC: &str = "Basic dXNlckBvcmc6cDpzcw==";

type Rule = (
    Option<SocketAddr>,
    Result<Option<&'static str>, (u16, String)>,
);
type SeenRx = tokio::sync::mpsc::UnboundedReceiver<(String, Option<String>)>;

fn tls_fixture(
    certs: &[&[u8]],
    srv: &[u8],
) -> TestResult<(Arc<rustls::RootCertStore>, Arc<rustls::ServerConfig>)> {
    let prov = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    for c in certs {
        roots.add(CertificateDer::from(c.to_vec()))?;
    }
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY.to_vec()));
    let b = rustls::ServerConfig::builder_with_provider(prov);
    let cert = vec![CertificateDer::from(srv.to_vec())];
    let mut cfg = b
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(cert, key)?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((Arc::new(roots), Arc::new(cfg)))
}

fn pump_once(src: &mut impl Read, dst: &mut impl Write, buf: &mut [u8]) -> bool {
    match src.read(buf) {
        Ok(0) => false,
        Ok(k) => dst.write_all(&buf[..k]).and_then(|()| dst.flush()).is_ok(),
        Err(e) => matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
    }
}

/// Spawns either a TLS SSE upstream (`tunnel = None`) or a TLS `https://` CONNECT proxy (`tunnel = Some(up)`).
fn spawn_tls(
    cfg: Arc<rustls::ServerConfig>,
    n: usize,
    tunnel: Option<SocketAddr>,
) -> TestResult<(SocketAddr, Arc<AtomicUsize>)> {
    let ln = StdListener::bind("127.0.0.1:0")?;
    let (addr, reqs) = (ln.local_addr()?, Arc::new(AtomicUsize::new(0)));
    let seen = Arc::clone(&reqs);
    std::thread::spawn(move || {
        let body = claude_hi();
        let h = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let resp = [h.as_bytes(), &body].concat();
        for _ in 0..n {
            let _ = (|| -> TestResult {
                let (sock, _) = ln.accept()?;
                let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                let mut tls = rustls::StreamOwned::new(
                    rustls::ServerConnection::new(Arc::clone(&cfg))?,
                    sock,
                );
                while tls.conn.is_handshaking() {
                    tls.conn.complete_io(&mut tls.sock)?;
                }
                let mut buf = [0_u8; 4096];
                let k = Read::read(&mut tls, &mut buf)?;
                if k == 0 {
                    return Ok(());
                }
                if let Some(up_addr) = tunnel {
                    if !String::from_utf8_lossy(&buf[..k]).starts_with("CONNECT provider.test:443 ")
                    {
                        return Ok(());
                    }
                    let mut up = StdStream::connect(up_addr)?;
                    let ms = Some(Duration::from_millis(50));
                    let _ = (up.set_read_timeout(ms), tls.sock.set_read_timeout(ms));
                    Write::write_all(&mut tls, b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
                    Write::flush(&mut tls)?;
                    for _ in 0..200 {
                        if !pump_once(&mut tls, &mut up, &mut buf)
                            || !pump_once(&mut up, &mut tls, &mut buf)
                        {
                            break;
                        }
                    }
                } else {
                    seen.fetch_add(1, Ordering::SeqCst);
                    let _ = (Write::write_all(&mut tls, &resp), Write::flush(&mut tls));
                }
                Ok(())
            })();
        }
    });
    Ok((addr, reqs))
}

async fn spawn_proxy(rules: Vec<Rule>) -> TestResult<(SocketAddr, SeenRx)> {
    let ln = TcpListener::bind("127.0.0.1:0").await?;
    let (addr, (tx, rx)) = (ln.local_addr()?, tokio::sync::mpsc::unbounded_channel());
    tokio::spawn(async move {
        for (up, rule) in rules {
            let Ok((mut c, _)) = ln.accept().await else {
                return;
            };
            let mut buf = [0_u8; 4096];
            let Ok(n) = c.read(&mut buf).await else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..n]);
            let mut lines = head.lines();
            let Some(t) = lines
                .next()
                .and_then(|l| l.strip_prefix("CONNECT "))
                .and_then(|r| r.split_whitespace().next())
            else {
                continue;
            };
            let auth = lines.find_map(|l| {
                l.split_once(':')
                    .filter(|(k, _)| k.eq_ignore_ascii_case("proxy-authorization"))
                    .map(|(_, v)| v.trim().to_owned())
            });
            let _ = tx.send((t.to_owned(), auth.clone()));
            match (up, rule) {
                (Some(u), Ok(w)) if w.is_none() || auth.as_deref() == w => {
                    if let Ok(mut s) = tokio::net::TcpStream::connect(u).await {
                        if c.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                            .await
                            .is_ok()
                        {
                            let _ = tokio::io::copy_bidirectional(&mut c, &mut s).await;
                        }
                    }
                }
                (_, Err((st, body))) => {
                    let _ = c.write_all(format!("HTTP/1.1 {st} E\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                }
                _ => {
                    let _ = c
                        .write_all(b"HTTP/1.1 407 A\r\nContent-Length: 0\r\n\r\n")
                        .await;
                }
            }
        }
    });
    Ok((addr, rx))
}

async fn send(
    base: &str,
    proxy: &str,
    roots: Option<&Arc<rustls::RootCertStore>>,
) -> TestResult<Vec<AttemptFragment>> {
    use crate::opener::tests as ot;
    let cred = crate::OpenerCredential::inject(
        grapt_types::AccountId::new("acct_p").ok_or("a")?,
        grapt_types::CredentialVersion::new("7").ok_or("v")?,
        CredentialPlacement::AnthropicApiKey,
        grapt_types::Secret::new("sk-ant-test-only".into()),
    )?;
    let ep = EndpointConfig::new().with_attempt_override(base);
    let mut op = AttemptOpener::route(
        ProtocolFamily::AnthropicMessages,
        deadlines(),
        limits(1),
        ep,
        ot::route(),
        "t",
        cred,
    )?
    .with_https_proxy(Some(HttpsProxy::parse(proxy)?));
    if let Some(rt) = roots {
        op = op.with_test_roots(Arc::clone(rt));
    }
    let reg = grapt_types::ModelRegistry::install(ot::catalog("v1"));
    let snap = ot::authority_of(ot::issue(&reg, "acct_p"));
    let mut req = anthropic_request();
    if let crate::request::ProviderRequest::AnthropicMessages(ref mut m) = req {
        m.model = snap.model().model_ref().clone();
    }
    let (_, mut rd) = op.open(ot::attempt("att_p1"), snap, req)?.into_parts();
    let mut out = Vec::new();
    while let Some(frag) = rd.next_fragment().await {
        out.push(frag);
    }
    Ok(out)
}

fn has_hint(f: &[AttemptFragment]) -> bool {
    f.iter().any(|x| matches!(x, AttemptFragment::ProviderFailure { class: ProviderFailureClass::Transport, message, .. } if message.contains("through the configured HTTPS proxy")))
}

#[test]
fn proxy_url_validation_and_redaction() -> Result<(), E> {
    let ok = [
        ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
        ("https://p.test:8443/", "https://p.test:8443"),
        ("http://[::1]:3128", "http://[::1]:3128"),
        ("http://u1:pw9@p.test:8080", "http://[redacted]@p.test:8080"),
        (
            "http://user%40org:p%3Ass@p.test:8080",
            "http://[redacted]@p.test:8080",
        ),
    ];
    for (raw, want) in ok {
        let p = HttpsProxy::parse(raw)?;
        assert!(p.redacted() == want && !format!("{p} {p:?}").contains("pw9"));
    }
    let big = format!("http://u1:pw9@p.test/{}", "a".repeat(MAX_HTTPS_PROXY_BYTES));
    let tl = E::TooLong {
        max_bytes: MAX_HTTPS_PROXY_BYTES,
    };
    let bad = [
        ("", E::Empty),
        (" ", E::ControlOrWhitespace),
        ("http://u1:pw9@p.test\n", E::ControlOrWhitespace),
        ("socks5://u1:pw9@p.test:1080", E::UnsupportedScheme),
        ("http://u1:pw9@", E::InvalidUrl),
        ("http://:pw9@p.test:80", E::MalformedCredentials),
        ("http://@proxy.test:8080", E::MalformedCredentials),
        ("http://${PROXY_HOST}:8080", E::InvalidHost),
        ("http://{h}:8080", E::InvalidHost),
        ("http://proxy\"host:8080", E::InvalidHost),
        ("http://proxy`host:8080", E::InvalidHost),
        ("http://proxy.test:0", E::InvalidPort),
        ("http://u1:pw9@p.test/x", E::UnexpectedPathOrQuery),
        ("http://u1:pw9@p.test?x", E::UnexpectedPathOrQuery),
        ("http://u1:pw9@p.test#x", E::UnexpectedPathOrQuery),
        ("bad-pw9", E::InvalidUrl),
        (big.as_str(), tl),
    ];
    for (raw, want) in bad {
        let e = HttpsProxy::parse(raw).err().unwrap_or(E::Empty);
        assert!(
            e == want && !format!("{e} {e:?}").contains("pw9"),
            "{raw:?} -> {e:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn connect_proxy_tunnels_https_enforces_tls_redacts_creds_and_bypasses_loopback() -> TestResult
{
    let (u, s, url) = (
        "proxy-user",
        "super-secret-proxy-password-9876",
        "https://provider.test/v1",
    );
    let (both, srv_cfg) = tls_fixture(&[PROVIDER_CERT, LB_CERT], PROVIDER_CERT)?;
    let (lb_r, lb_cfg) = tls_fixture(&[LB_CERT], LB_CERT)?;
    let (srv, reqs) = spawn_tls(Arc::clone(&srv_cfg), 4, None)?;
    let (lb_srv, lb_reqs) = spawn_tls(Arc::clone(&lb_cfg), 2, None)?;
    let rules = vec![
        (Some(srv), Ok(None)),
        (Some(srv), Ok(Some(BASIC))),
        (Some(srv), Ok(Some(BASIC_ENC))),
        (None, Err((407, format!("denied {u}:{s}")))),
        (None, Err((502, format!("gw {u}:{s}")))),
        (Some(lb_srv), Ok(None)),
    ];
    let (p, mut rx) = spawn_proxy(rules).await?;
    let host = String::from("provider.test:443");
    let ok_p = [
        (format!("http://{p}"), None),
        (format!("http://{u}:{s}@{p}"), Some(BASIC.into())),
        (
            format!("http://user%40org:p%3Ass@{p}"),
            Some(BASIC_ENC.into()),
        ),
    ];
    for (pu, auth) in ok_p {
        let f = send(url, &pu, Some(&both)).await?;
        assert!(text_of(&f) == "Hi" && finish_of(&f) == Some(FinishReason::Stop));
        assert_eq!(rx.recv().await, Some((host.clone(), auth)));
    }
    assert_eq!(reqs.load(Ordering::SeqCst), 3);
    let dead = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    for a in [p, p, dead] {
        let f = send(url, &format!("http://{u}:{s}@{a}"), Some(&both)).await?;
        let t = format!("{f:?}");
        assert!(has_hint(&f) && !t.contains(s) && !t.contains(u), "{t}");
    }
    let _ = (rx.recv().await, rx.recv().await);
    let f = send(url, &format!("http://{p}"), Some(&lb_r)).await?;
    assert!(has_hint(&f) && lb_reqs.load(Ordering::SeqCst) == 0);
    assert_eq!(rx.recv().await.map(|x| x.0), Some(host));
    let (tls_p, _) = spawn_tls(Arc::clone(&lb_cfg), 1, Some(srv))?;
    assert_eq!(
        text_of(&send(url, &format!("https://{tls_p}"), Some(&both)).await?),
        "Hi"
    );
    let (bad_p, _) = spawn_tls(Arc::clone(&srv_cfg), 1, Some(srv))?;
    let f = send(url, &format!("https://{u}:{s}@{bad_p}"), Some(&both)).await?;
    let t = format!("{f:?}");
    assert!(has_hint(&f) && !t.contains(s) && !t.contains(u) && reqs.load(Ordering::SeqCst) == 4);
    let trap = StdListener::bind("127.0.0.1:0")?;
    trap.set_nonblocking(true)?;
    let tu = format!("http://{}", trap.local_addr()?);
    let lb_http = serve(200, &[], vec![claude_hi()]).await;
    let r1 = send(&format!("https://{lb_srv}/v1"), &tu, Some(&lb_r)).await?;
    let r2 = send(&lb_http.base, &tu, None).await?;
    assert!(text_of(&r1) == "Hi" && text_of(&r2) == "Hi");
    let port = dead.port();
    for h in ["localhost.", "[::1]", "[::ffff:127.0.0.1]"] {
        let _ = send(&format!("https://{h}:{port}/v1"), &tu, Some(&lb_r)).await?;
    }
    assert!(matches!(trap.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock));
    Ok(())
}
