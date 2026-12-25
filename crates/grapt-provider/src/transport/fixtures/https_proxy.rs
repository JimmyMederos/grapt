//! Real-wire HTTP CONNECT proxy, validation, redaction, and TLS witnesses.

use super::*;
use crate::fragment::ProviderFailureClass;
use crate::transport::client::ClientFactory;
use crate::{EndpointConfig, HttpsProxy, HttpsProxyError as E, MAX_HTTPS_PROXY_BYTES};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io::{ErrorKind, Read, Write};
use std::net::SocketAddr;

const PROVIDER_CERT: &[u8] = include_bytes!("../../../tests/fixtures/tls/provider-test-only.der");
const LB_CERT: &[u8] = include_bytes!("../../../tests/fixtures/tls/loopback-test-only.der");
const KEY: &[u8] = include_bytes!("../../../tests/fixtures/tls/loopback-test-only-key.pk8");
const BASIC: &str = "Basic cHJveHktdXNlcjpzdXBlci1zZWNyZXQtcHJveHktcGFzc3dvcmQtOTg3Ng==";

fn tls_fixture(cert: &[u8]) -> TestResult<(Arc<rustls::RootCertStore>, Arc<rustls::ServerConfig>)> {
    let prov = Arc::new(rustls::crypto::ring::default_provider());
    let der = CertificateDer::from(cert.to_vec());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der.clone())?;
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY.to_vec()));
    let b = rustls::ServerConfig::builder_with_provider(prov);
    let mut cfg = b
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![der], key)?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((Arc::new(roots), Arc::new(cfg)))
}

fn spawn_tls(
    cfg: Arc<rustls::ServerConfig>,
    n: usize,
) -> TestResult<(SocketAddr, Arc<AtomicUsize>)> {
    let ln = std::net::TcpListener::bind("127.0.0.1:0")?;
    let (addr, reqs) = (ln.local_addr()?, Arc::new(AtomicUsize::new(0)));
    let seen = Arc::clone(&reqs);
    std::thread::spawn(move || {
        let body = claude_hi();
        let h = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let resp = [h.as_bytes(), &body].concat();
        for _ in 0..n {
            let Ok((sock, _)) = ln.accept() else { return };
            let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
            if let Ok(conn) = rustls::ServerConnection::new(Arc::clone(&cfg)) {
                let mut s = rustls::StreamOwned::new(conn, sock);
                while s.conn.is_handshaking() && s.conn.complete_io(&mut s.sock).is_ok() {}
                if Read::read(&mut s, &mut [0_u8; 4096]).unwrap_or(0) > 0 {
                    seen.fetch_add(1, Ordering::SeqCst);
                    let _ = (Write::write_all(&mut s, &resp), Write::flush(&mut s));
                }
            }
        }
    });
    Ok((addr, reqs))
}

type ProxyRule = (
    Option<SocketAddr>,
    Result<Option<&'static str>, (u16, String)>,
);
type SeenRx = tokio::sync::mpsc::UnboundedReceiver<(String, Option<String>)>;

async fn spawn_proxy(rules: Vec<ProxyRule>) -> TestResult<(SocketAddr, SeenRx)> {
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
            let first = lines.next().and_then(|l| l.strip_prefix("CONNECT "));
            let Some(t) = first.and_then(|r| r.split_whitespace().next()) else {
                continue;
            };
            let auth = lines.find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("proxy-authorization")
                    .then(|| v.trim().to_owned())
            });
            let _ = tx.send((t.to_owned(), auth.clone()));
            match (up, rule) {
                (Some(u), Ok(w)) if w.is_none() || auth.as_deref() == w => {
                    if let Ok(mut s) = tokio::net::TcpStream::connect(u).await {
                        let ok = b"HTTP/1.1 200 Connection Established\r\n\r\n";
                        if c.write_all(ok).await.is_ok() {
                            let _ = tokio::io::copy_bidirectional(&mut c, &mut s).await;
                        }
                    }
                }
                (_, Err((st, body))) => {
                    let r = format!(
                        "HTTP/1.1 {st} E\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = c.write_all(r.as_bytes()).await;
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

async fn send_via(
    base: &str,
    proxy: &str,
    roots: Option<&Arc<rustls::RootCertStore>>,
) -> TestResult<Vec<AttemptFragment>> {
    let fam = ProtocolFamily::AnthropicMessages;
    let ep = EndpointConfig::new()
        .with_attempt_override(base)
        .resolve(fam)?;
    let f = if ep.is_plaintext_loopback() {
        ClientFactory::loopback()
    } else {
        ClientFactory::https()
    };
    let mut f = f.with_https_proxy(Some(HttpsProxy::parse(proxy)?));
    if let Some(r) = roots {
        f = f.with_test_roots(Arc::clone(r));
    }
    let ad = ProviderAdapter::new(f, deadlines(), 1);
    let inp = AttemptInput {
        attempt: grapt_types::PhysicalAttemptId::new("att_p").ok_or("att")?,
        endpoint: ep.bind(fam, route()),
        lease: lease(CredentialPlacement::AnthropicApiKey),
        request: anthropic_request(),
        user_agent: "grapt-proxy-test".to_owned(),
    };
    Ok(drain(ad.open(inp).await?).await)
}

#[test]
fn proxy_url_validation_and_redaction() -> Result<(), E> {
    for (raw, want) in [
        ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
        ("https://p.test:8443/", "https://p.test:8443"),
        ("http://[::1]:3128", "http://[::1]:3128"),
        ("http://u1:pw9@p.test:8080", "http://[redacted]@p.test:8080"),
    ] {
        let p = HttpsProxy::parse(raw)?;
        assert!(p.redacted() == want && !format!("{p} {p:?}").contains("pw9"));
    }
    let big = format!("http://u1:pw9@p.test/{}", "a".repeat(MAX_HTTPS_PROXY_BYTES));
    let cases = [
        ("", E::Empty),
        (" ", E::ControlOrWhitespace),
        ("http://u1:pw9@p.test\n", E::ControlOrWhitespace),
        ("socks5://u1:pw9@p.test:1080", E::UnsupportedScheme),
        ("http://u1:pw9@", E::InvalidUrl),
        ("http://:pw9@p.test:80", E::MalformedCredentials),
        ("http://u1:pw9@p.test/x", E::UnexpectedPathOrQuery),
        ("http://u1:pw9@p.test?x", E::UnexpectedPathOrQuery),
        ("http://u1:pw9@p.test#x", E::UnexpectedPathOrQuery),
        ("bad-pw9", E::InvalidUrl),
        (
            big.as_str(),
            E::TooLong {
                max_bytes: MAX_HTTPS_PROXY_BYTES,
            },
        ),
    ];
    for (raw, want) in cases {
        let e = HttpsProxy::parse(raw).err().unwrap_or(E::Empty);
        assert!(e == want && !format!("{e} {e:?}").contains("pw9"));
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
    let ((roots, cfg), (lb_r, lb_cfg)) = (tls_fixture(PROVIDER_CERT)?, tls_fixture(LB_CERT)?);
    let ((srv, reqs), (lb_srv, lb_reqs)) = (spawn_tls(cfg, 2)?, spawn_tls(lb_cfg, 2)?);
    let (p, mut rx) = spawn_proxy(vec![
        (Some(srv), Ok(None)),
        (Some(srv), Ok(Some(BASIC))),
        (None, Err((407, format!("denied {u}:{s}")))),
        (None, Err((502, format!("gw {u}:{s}")))),
        (Some(lb_srv), Ok(None)),
    ])
    .await?;
    let is_err = |f: &[AttemptFragment]| {
        matches!(
            f.last(),
            Some(AttemptFragment::ProviderFailure {
                class: ProviderFailureClass::Transport,
                ..
            })
        )
    };

    let f = send_via(url, &format!("http://{p}"), Some(&roots)).await?;
    assert!(text_of(&f) == "Hi" && finish_of(&f) == Some(FinishReason::Stop));
    assert_eq!(rx.recv().await, Some(("provider.test:443".into(), None)));
    let f = send_via(url, &format!("http://{u}:{s}@{p}"), Some(&roots)).await?;
    assert!(text_of(&f) == "Hi" && reqs.load(Ordering::SeqCst) == 2);
    assert_eq!(
        rx.recv().await,
        Some(("provider.test:443".into(), Some(BASIC.into())))
    );

    let dead = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    for a in [p, p, dead] {
        let f = send_via(url, &format!("http://{u}:{s}@{a}"), Some(&roots)).await?;
        let txt = format!("{f:?}");
        assert!(is_err(&f) && !txt.contains(s) && !txt.contains(u), "{txt}");
    }
    let _ = (rx.recv().await, rx.recv().await);
    assert!(
        is_err(&send_via(url, &format!("http://{p}"), Some(&lb_r)).await?)
            && lb_reqs.load(Ordering::SeqCst) == 0
    );
    assert_eq!(
        rx.recv().await.map(|x| x.0).as_deref(),
        Some("provider.test:443")
    );

    let trap = std::net::TcpListener::bind("127.0.0.1:0")?;
    trap.set_nonblocking(true)?;
    let tu = format!("http://{}", trap.local_addr()?);
    let lb_http = serve(200, &[], vec![claude_hi()]).await;
    assert_eq!(
        text_of(&send_via(&format!("https://{lb_srv}/v1"), &tu, Some(&lb_r)).await?),
        "Hi"
    );
    assert_eq!(text_of(&send_via(&lb_http.base, &tu, None).await?), "Hi");
    assert!(matches!(trap.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock));
    Ok(())
}
