//! Bounded HTTP request/response helpers shared by the real-server journeys.
use super::http_request::answer_with_headers;
pub(super) use super::http_request::{
    json_with_read_timeout, percent_encode, request, request_with_read_timeout,
};
use super::*;

/// How long a helper keeps retrying a transient capacity wait on a safe read.
///
/// The server's own reader wait is 500 ms, so this covers several of them. It is
/// deliberately far below the journey's overall wall-clock budget: a genuinely
/// unavailable server still fails the test, just a little later.
const TRANSIENT_READ_DEADLINE: Duration = Duration::from_secs(5);
/// The wait when a transient answer carries no usable `Retry-After`.
const DEFAULT_RETRY_AFTER: Duration = Duration::from_millis(150);

/// Queues `text` as input `id` and wakes the Session for it.
pub(super) fn prompt(address: SocketAddr, session: &str, id: &str, text: &str) {
    let body = serde_json::json!({"id": id, "text": text, "delivery": "queue", "resume": true});
    let path = format!("/api/session/{session}/prompt");
    json(address, "POST", &path, &body.to_string());
}

/// A JSON body, retrying a transient capacity wait on a SAFE read only.
///
/// The client retries 408/429/5xx (`ClientError::is_transient`). A reader busy for
/// its own 500 ms wait answers 503 with `Retry-After`, so a single `assert_eq!(200)`
/// turned an ordinary capacity wait on a loaded machine into a failed journey.
///
/// Only GET and HEAD are retried. A mutation that answers 503 is returned to the
/// caller exactly as it arrived: the server may have committed before it said so,
/// and silently re-sending a write would hide the first attempt's outcome behind a
/// second, unrelated one. A 4xx is never retried either.
pub(super) fn json(address: SocketAddr, method: &str, path: &str, body: &str) -> serde_json::Value {
    // Co-located fixtures explicitly select their files. Use request() for
    // assertions about what a server does when the location is omitted.
    let fixture_body = if method == "POST" && path == "/api/session" {
        process_fixture::legacy_session_location(address).and_then(|directory| {
            let mut value: serde_json::Value = serde_json::from_str(body).ok()?;
            let request = value.as_object_mut()?;
            if request.contains_key("location") {
                return None;
            }
            request.insert(
                "location".to_owned(),
                serde_json::json!({"directory": directory}),
            );
            Some(value.to_string())
        })
    } else {
        None
    };
    let body = fixture_body.as_deref().unwrap_or(body);
    let deadline = tokio::time::Instant::now() + TRANSIENT_READ_DEADLINE;
    loop {
        let response = answer_with_headers(
            address,
            method,
            path,
            body,
            Duration::from_secs(8),
            Some(AUTHORIZATION),
            if path == "/api/session/active" {
                "X-Grapt-Active-Capabilities: provider-waiting, woken-by\r\n"
            } else {
                ""
            },
        );
        let retryable = is_transient(response.status) && is_safe(method);
        if !retryable || tokio::time::Instant::now() >= deadline {
            assert_eq!(
                response.status,
                200,
                "{path}: {}",
                String::from_utf8_lossy(&response.body)
            );
            return decode_body(path, &response.body);
        }
        // Wait as the server asked, bounded by the overall read budget so a
        // pathological header cannot hold the helper past its own deadline.
        let wait = response.retry_after.unwrap_or(DEFAULT_RETRY_AFTER);
        std::thread::sleep(wait.min(deadline - tokio::time::Instant::now()));
    }
}

/// Methods that may be re-sent without a second effect.
fn is_safe(method: &str) -> bool {
    matches!(method, "GET" | "HEAD")
}

/// The statuses the real client treats as transient, plus a 503 from a busy reader.
fn is_transient(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

fn decode_body(path: &str, bytes: &[u8]) -> serde_json::Value {
    serde_json::from_slice(bytes).unwrap_or_else(|error| {
        let at = error.column().saturating_sub(1).min(bytes.len());
        let window = &bytes[at.saturating_sub(120)..(at + 40).min(bytes.len())];
        panic!(
            "{path} response was not JSON: {error}; {} bytes, near: {:?}",
            bytes.len(),
            String::from_utf8_lossy(window)
        )
    })
}

#[path = "http/retry_review.rs"]
mod retry_review;
