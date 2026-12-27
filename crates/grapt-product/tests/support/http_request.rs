//! Request framing shared by loopback server tests.
use super::AUTHORIZATION;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// One response: its status, the `Retry-After` it named, and its body.
///
/// `Retry-After` is parsed rather than discarded: a helper that claims to honour
/// it and then sleeps its own constant would retry before the server asked and
/// flood a busy reader.
pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) retry_after: Option<Duration>,
    pub(super) body: Vec<u8>,
}

pub(super) fn request(address: SocketAddr, method: &str, path: &str, body: &str) -> (u16, Vec<u8>) {
    request_with_read_timeout(address, method, path, body, Duration::from_secs(8))
}

pub(super) fn request_with_read_timeout(
    address: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    read_timeout: Duration,
) -> (u16, Vec<u8>) {
    let answer = answer(
        address,
        method,
        path,
        body,
        read_timeout,
        Some(AUTHORIZATION),
    );
    (answer.status, answer.body)
}

pub(super) fn answer(
    address: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    read_timeout: Duration,
    authorization: Option<&str>,
) -> Answer {
    answer_with_headers(address, method, path, body, read_timeout, authorization, "")
}

pub(super) fn answer_with_headers(
    address: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    read_timeout: Duration,
    authorization: Option<&str>,
    extra: &str,
) -> Answer {
    let mut stream = TcpStream::connect(address)
        .unwrap_or_else(|error| panic!("connect {path} failed: {error}"));
    stream
        .set_read_timeout(Some(read_timeout))
        .unwrap_or_else(|error| panic!("request timeout failed: {error}"));
    let headers = authorization
        .map(|token| format!("Authorization: {token}\r\nContent-Type: application/json\r\n"))
        .unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\n{headers}{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .unwrap_or_else(|error| panic!("write {path} failed: {error}"));
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap_or_else(|error| {
        panic!(
            "read {path} failed: {error}; received {} bytes, bounded prefix: {}",
            bytes.len(),
            String::from_utf8_lossy(&bytes[..bytes.len().min(2048)])
        )
    });
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("{path} returned no headers"));
    let head = String::from_utf8_lossy(&bytes[..split]);
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|raw| raw.parse().ok())
        .unwrap_or_else(|| panic!("{path} returned no status"));
    let body = &bytes[split + 4..];
    let chunked = head
        .lines()
        .any(|line| line.eq_ignore_ascii_case("transfer-encoding: chunked"));
    let body = if chunked {
        dechunk(path, body)
    } else {
        body.to_vec()
    };
    Answer {
        status,
        retry_after: retry_after(&head),
        body,
    }
}

/// The `Retry-After` a response named, in seconds, when it named one.
fn retry_after(head: &str) -> Option<Duration> {
    head.lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("retry-after")
                .then(|| value.trim().parse::<u64>().ok())
        })
        .flatten()
        .map(Duration::from_secs)
}

/// A chunked HTTP/1.1 body, reassembled; a large response arrives this way.
fn dechunk(path: &str, mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let line = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .unwrap_or_else(|| panic!("{path}: chunk size line unterminated"));
        let size = std::str::from_utf8(&body[..line])
            .ok()
            .and_then(|raw| usize::from_str_radix(raw.split(';').next()?.trim(), 16).ok())
            .unwrap_or_else(|| panic!("{path}: chunk size unreadable"));
        body = &body[line + 2..];
        if size == 0 {
            return out;
        }
        assert!(body.len() >= size + 2, "{path}: chunk truncated");
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

pub(super) fn json_with_read_timeout(
    address: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    read_timeout: Duration,
) -> serde_json::Value {
    let (status, bytes) = request_with_read_timeout(address, method, path, body, read_timeout);
    assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("{path} response was not JSON: {error}"))
}

pub(super) fn percent_encode(raw: &str) -> String {
    raw.as_bytes()
        .iter()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(*byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}
