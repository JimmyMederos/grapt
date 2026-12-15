use super::*;
use crate::transport::{FramePoll, Transport, WireResponse};

/// The contract double with one scripted answer for every shell run.
#[derive(Debug)]
struct ShellPeer {
    inner: ContractDouble,
    answer: (u16, Vec<u8>),
    sent: Vec<WireRequest>,
}
impl Transport for ShellPeer {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        if request.operation() != Operation::Session(SessionOperation::Shell) {
            return self.inner.call(request);
        }
        self.sent.push(request.clone());
        Ok(WireResponse {
            status: self.answer.0,
            body: self.answer.1.clone(),
        })
    }
}
impl Connection for ShellPeer {
    fn poll_frame(&mut self) -> Result<FramePoll, TransportError> {
        self.inner.poll_frame()
    }
    fn resubscribe(&mut self) {
        self.inner.resubscribe();
    }
    fn subscribed(&self) -> bool {
        self.inner.subscribed()
    }
}

fn run(status: u16, body: &[u8], command: &str) -> (Result<(), ClientError>, Vec<WireRequest>) {
    let peer = ShellPeer {
        inner: ContractDouble::new(),
        answer: (status, body.to_vec()),
        sent: Vec::new(),
    };
    let mut client = Client::new(peer, Bounds::PRODUCTION);
    client
        .select_first_offer()
        .unwrap_or_else(|error| panic!("offer: {error}"));
    client
        .create_session()
        .unwrap_or_else(|error| panic!("Session: {error}"));
    let Some(session) = client.selected.clone() else {
        panic!("the created Session was not selected");
    };
    let result = client.run_session_shell(&session, command);
    let sent = std::mem::take(&mut client.connection.sent);
    assert!(sent
        .iter()
        .all(|request| request.path() == format!("/api/session/{}/shell", session.as_inner())));
    (result, sent)
}

#[test]
fn shell_sends_the_frozen_body_and_settles_only_on_an_empty_204() {
    let (result, sent) = run(204, b"", "ls -la");
    assert!(result.is_ok(), "{result:?}");
    let body: serde_json::Value = serde_json::from_slice(sent[0].body().unwrap_or_default())
        .unwrap_or_else(|error| panic!("shell body: {error}"));
    assert_eq!(body, serde_json::json!({"command": "ls -la"}));
    for (status, body) in [(200, &b"{}"[..]), (204, &b"{}"[..])] {
        let (result, _) = run(status, body, "pwd");
        assert!(
            matches!(result, Err(ClientError::Body { .. })),
            "HTTP {status} with a body was taken as a shell acknowledgement"
        );
    }
}

#[test]
fn shell_refused_by_a_running_turn_keeps_the_service_message() {
    let conflict = serde_json::json!({"_tag":"ConflictError","message":"A turn is running; wait for it to finish.","resource":"session"}).to_string();
    let (refused, _) = run(409, conflict.as_bytes(), "make");
    assert!(
        matches!(&refused, Err(ClientError::Refused { status: 409, message, .. }) if message.contains("turn is running")),
        "{refused:?}"
    );
}
