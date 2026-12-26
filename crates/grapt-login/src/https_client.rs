//! The bounded HTTP client sign-in exchanges use: platform-verified TLS,
//! 30-second limits, no proxy, no redirects and no idle connections; and the
//! form encoding their token requests send.
use std::sync::Arc;
use std::time::Duration;

use rustls_platform_verifier::BuilderVerifierExt;

/// The client could not be built on this platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unavailable;

/// A bounded client, refusing plaintext unless `https_only` is false.
pub(crate) fn bounded(https_only: bool) -> Result<reqwest::Client, Unavailable> {
    bounded_with(https_only, Duration::from_secs(30), Duration::from_secs(30))
}

/// [`bounded`] with explicit connect and whole-request limits.
pub(crate) fn bounded_with(
    https_only: bool,
    connect: Duration,
    total: Duration,
) -> Result<reqwest::Client, Unavailable> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| Unavailable)?
        .with_platform_verifier()
        .map_err(|_| Unavailable)?
        .with_no_client_auth();
    reqwest::Client::builder()
        .connect_timeout(connect)
        .timeout(total)
        .pool_max_idle_per_host(0)
        .pool_idle_timeout(None)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .https_only(https_only)
        .use_preconfigured_tls(tls)
        .build()
        .map_err(|_| Unavailable)
}

/// `application/x-www-form-urlencoded`, percent-encoding everything outside
/// the unreserved set.
pub(crate) fn form(pairs: &[(&str, &str)]) -> String {
    let encode = |text: &str| {
        text.bytes()
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    char::from(byte).to_string()
                }
                byte => format!("%{byte:02X}"),
            })
            .collect::<String>()
    };
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

pub(crate) async fn read_bounded<E>(
    response: reqwest::Response,
    cap: usize,
    interrupted: E,
    too_large: E,
) -> Result<Vec<u8>, E> {
    let mut bytes = Vec::new();
    read_into(response, &mut bytes, cap, interrupted, too_large).await?;
    Ok(bytes)
}

/// Read directly into the caller's buffer so token exchanges can zeroize
/// partial bodies even on cancellation or failure. Discard transport details
/// here because a request URL may carry credentials.
pub(crate) async fn read_into<E>(
    mut response: reqwest::Response,
    bytes: &mut Vec<u8>,
    cap: usize,
    interrupted: E,
    too_large: E,
) -> Result<(), E> {
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= cap.saturating_sub(bytes.len()) => {
                bytes.extend_from_slice(&chunk);
            }
            Ok(Some(_)) => return Err(too_large),
            Ok(None) => return Ok(()),
            Err(_) => return Err(interrupted),
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn chunked_bodies_distinguish_exact_limit_overflow_and_interruption(
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::ErrorKind::{Interrupted, InvalidData};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/", listener.local_addr()?);
    let client = bounded(false).map_err(|_| "client unavailable")?;
    for (tail, expected) in [
        ("1\r\nc\r\n0\r\n\r\n", Ok(b"abc".to_vec())),
        ("2\r\ncd\r\n0\r\n\r\n", Err(InvalidData)),
        ("1\r\n", Err(Interrupted)),
    ] {
        let serve = async {
            let (mut socket, _) = listener.accept().await?;
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") && head.len() <= 8192 {
                head.push(socket.read_u8().await?);
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n")
                .await?;
            socket.write_all(tail.as_bytes()).await
        };
        let (sent, response) = tokio::join!(serve, client.get(&url).send());
        sent?;
        assert_eq!(
            read_bounded(response?, 3, Interrupted, InvalidData).await,
            expected
        );
    }
    Ok(())
}
