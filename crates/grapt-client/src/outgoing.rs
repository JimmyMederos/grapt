//! What a request carries, whatever carries it: its target, its headers and
//! its time allowance. Every connection builds its requests here, so a socket
//! and an in-process host are sent the same thing.
use std::time::Duration;

use crate::contract::{IntegrationOperation, Method, Operation, SessionOperation};

/// Total allowance for acquiring one ordinary response.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How long one request may take to answer.
pub(crate) fn allowance(operation: Operation) -> Duration {
    match operation {
        // History may wait for durable state and render stored tool results.
        // Keep the same bounded allowance as the CLI rather than the shorter
        // control/health window, including incremental recovery and tool reads.
        Operation::Session(SessionOperation::MessageList)
        | Operation::Session(SessionOperation::Snapshot) => Duration::from_secs(30),
        // Covers interrupt drain, cleanup, and pending-input resume. A deletion
        // interrupts too, then erases the history.
        Operation::Session(SessionOperation::Interrupt)
        | Operation::Session(SessionOperation::Delete) => Duration::from_secs(60),
        // A shell run answers once the command has ended.
        Operation::Session(SessionOperation::Shell) => Duration::from_secs(600),
        // Key setup performs bounded provider checks before confirmation.
        Operation::Integration(IntegrationOperation::KeyConnect) => {
            grapt_api::wire::INTEGRATION_KEY_CONNECT_WAIT
        }
        // A selection naming a model still being discovered waits for it.
        Operation::Session(SessionOperation::Create)
        | Operation::Session(SessionOperation::ModelSelect) => {
            grapt_api::wire::SESSION_MODEL_SELECT_ALLOWANCE
        }
        _ => READ_TIMEOUT,
    }
}

/// The bytes `query` takes after the `?`, exactly as [`target`] writes it.
pub(crate) fn encoded_query_bytes(query: &[(String, String)]) -> usize {
    let pairs: usize = query
        .iter()
        .map(|(key, value)| key.len() + 1 + crate::percent::encode(value).len())
        .sum();
    pairs + query.len().saturating_sub(1)
}

/// The path with its encoded query, as a request line names it.
///
/// The KEY is written as given rather than encoded. Keys here are literals
/// this crate spells — `order`, `cursor`, `location[directory]` — and
/// encoding the brackets would produce a parameter name the server's own
/// query reader does not recognise.
pub(crate) fn target(path: &str, query: &[(String, String)]) -> String {
    let mut target = path.to_owned();
    for (index, (key, value)) in query.iter().enumerate() {
        target.push(if index == 0 { '?' } else { '&' });
        target.push_str(key);
        target.push('=');
        target.push_str(&crate::percent::encode(value));
    }
    target
}

/// The headers of an exchange with caller-selected request policy.
pub(crate) fn request_headers<'a>(
    authorization: Option<&str>,
    accept: &str,
    extra: &[(&'a str, String)],
    has_body: bool,
) -> Vec<(&'a str, String)> {
    let mut headers = Vec::with_capacity(extra.len() + 3);
    if let Some(authorization) = authorization {
        headers.push(("Authorization", authorization.to_owned()));
    }
    headers.push(("Accept", accept.to_owned()));
    headers.extend(extra.iter().cloned());
    if has_body {
        headers.push(("Content-Type", "application/json".to_owned()));
    }
    headers
}

/// The headers one request carries, in order. Framing headers such as a
/// socket's `Host` and `Content-Length` belong to the connection that frames.
pub(crate) fn headers(
    method: Method,
    path: &str,
    authorization: &str,
    resume: Option<&str>,
    has_body: bool,
) -> Vec<(&'static str, String)> {
    let mut headers = request_headers(Some(authorization), "application/json", &[], false);
    if method == Method::Get && path == "/api/event" {
        headers.push(("X-Grapt-Approver", "*".to_owned()));
        if let Some(id) = resume {
            headers.push(("Last-Event-ID", id.to_owned()));
        }
    }
    // This client is the one an operator drives: it always runs a window, so
    // every Session it creates is an interactive launch. Stating that at
    // creation is what stops a window that later closes from being treated
    // as the launch that may run unwatched. The server records it as a
    // durable fact; without it the Session would rely on the fallback that
    // infers a mode from window presence at the first prompt.
    if method == Method::Post && path == "/api/session" {
        headers.push(("X-Grapt-Launch", "interactive".to_owned()));
    }
    if has_body {
        headers.push(("Content-Type", "application/json".to_owned()));
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selection_is_allowed_the_services_whole_refresh_wait() {
        for operation in [
            Operation::Session(SessionOperation::Create),
            Operation::Session(SessionOperation::ModelSelect),
        ] {
            assert!(allowance(operation) > grapt_api::wire::SESSION_MODEL_REFRESH_WAIT);
        }
    }
}
