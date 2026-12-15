use super::*;
use crate::transport::{FramePoll, Transport, WireResponse};
#[derive(Debug)]
struct UndoConnection {
    inner: ContractDouble,
    lose: usize,
    conflicts: usize,
    commits: Vec<Vec<u8>>,
    applied: Vec<Operation>,
    status: &'static str,
}
impl Transport for UndoConnection {
    fn call(&mut self, request: &WireRequest) -> Result<WireResponse, TransportError> {
        let operation = request.operation();
        if !matches!(
            operation,
            Operation::Session(SessionOperation::UndoPreview)
                | Operation::Session(SessionOperation::Undo)
                | Operation::Session(SessionOperation::RedoPreview)
                | Operation::Session(SessionOperation::Redo)
        ) {
            return self.inner.call(request);
        }
        let session =
            request
                .path()
                .split('/')
                .nth(3)
                .ok_or_else(|| TransportError::Unavailable {
                    reason: "Session missing".into(),
                })?;
        let body = if matches!(
            operation,
            Operation::Session(SessionOperation::UndoPreview)
                | Operation::Session(SessionOperation::RedoPreview)
        ) {
            serde_json::json!({"data":{"sessionID":session,"inputID":"msg_undo_fixture","target":"checkpoint_fixture","paths":["a.txt","b.txt"],"incompletePatches":0,"writes":1,"deletes":1,"bytes":8}})
        } else {
            self.commits
                .push(request.body().unwrap_or_default().to_vec());
            self.applied.push(operation);
            if self.lose > 0 {
                self.lose -= 1;
                return Err(TransportError::AfterSend {
                    reason: "injected lost file-undo reply".into(),
                });
            }
            if self.conflicts > 0 {
                self.conflicts -= 1;
                return Ok(WireResponse {
                    status: 409,
                    body: serde_json::json!({"_tag":"ConflictError","message":"The pending input prevents reconciliation.","resource":"execution"}).to_string().into_bytes(),
                });
            }
            serde_json::json!({"data":{"sessionID":session,"inputID":"msg_undo_fixture","target":"checkpoint_fixture","status":self.status,"message":"fixture journal outcome"}})
        };
        Ok(WireResponse {
            status: 200,
            body: body.to_string().into_bytes(),
        })
    }
}
impl Connection for UndoConnection {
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
fn fixture(lose: usize, status: &'static str) -> Client<UndoConnection> {
    let mut client = Client::new(
        UndoConnection {
            inner: ContractDouble::new(),
            lose,
            conflicts: 0,
            commits: Vec::new(),
            applied: Vec::new(),
            status,
        },
        Bounds::PRODUCTION,
    );
    client
        .select_first_offer()
        .unwrap_or_else(|error| panic!("offer: {error}"));
    client
        .create_session()
        .unwrap_or_else(|error| panic!("Session: {error}"));
    client
}
fn preview(client: &mut Client<UndoConnection>) -> Result<String, ClientError> {
    let first = client.prepare_file_undo();
    reported(run_steps(client, first)?)
}

fn apply(client: &mut Client<UndoConnection>) -> Result<String, ClientError> {
    let first = client.prepare_apply_file_undo();
    reported(run_steps(client, first)?)
}

fn redo_preview(client: &mut Client<UndoConnection>) -> Result<String, ClientError> {
    let first = client.prepare_file_redo();
    reported(run_steps(client, first)?)
}

fn redo_apply(client: &mut Client<UndoConnection>) -> Result<String, ClientError> {
    let first = client.prepare_apply_file_redo();
    reported(run_steps(client, first)?)
}

fn reported(done: Done) -> Result<String, ClientError> {
    match done {
        Done::Reported(message) => Ok(message),
        _ => Err(ClientError::InvalidInput(
            "file undo settled without its report",
        )),
    }
}
#[test]
fn pu_undo_requires_a_preview_and_retries_only_its_exact_target() {
    let mut client = fixture(1, "applied");
    assert!(apply(&mut client).is_err());
    preview(&mut client).unwrap_or_else(|error| panic!("preview: {error}"));
    assert!(client.visible_file_undo().is_some());
    let receipt = apply(&mut client).unwrap_or_else(|error| panic!("apply: {error}"));
    assert_eq!(receipt, "fixture journal outcome");
    assert!(client.visible_file_undo().is_none());
    assert_eq!(client.connection.commits.len(), 2);
    assert_eq!(client.connection.commits[0], client.connection.commits[1]);
}
#[test]
fn pu_lost_undo_replies_block_prompts_until_the_same_journal_receipt_arrives() {
    let mut client = fixture(2, "quarantined");
    preview(&mut client).unwrap_or_else(|error| panic!("preview: {error}"));
    assert!(matches!(
        apply(&mut client),
        Err(ClientError::UndoUnconfirmed)
    ));
    assert_eq!(
        client.submit_prompt("new edits"),
        Err(ClientError::UndoUnconfirmed)
    );
    assert!(matches!(
        preview(&mut client),
        Err(ClientError::UndoUnconfirmed)
    ));
    assert!(matches!(
        client.prepare_rewind(1, None),
        Err(ClientError::UndoUnconfirmed)
    ));
    let receipt = apply(&mut client).unwrap_or_else(|error| panic!("reconcile: {error}"));
    assert_eq!(receipt, "fixture journal outcome");
    assert!(client
        .connection
        .commits
        .windows(2)
        .all(|calls| calls[0] == calls[1]));
    assert!(client.submissions.undo.uncertain.is_none());
}

#[test]
fn pu_undo_refusal_preserves_its_cause_without_hiding_uncertain_server_failures() {
    let client = fixture(0, "applied");
    let body = serde_json::json!({"_tag":"ConflictError","message":"File undo unavailable: the capture baseline changed.","resource":"execution"}).to_string().into_bytes();
    for operation in [
        Operation::Session(SessionOperation::UndoPreview),
        Operation::Session(SessionOperation::Undo),
    ] {
        let error = client.accept_response(
            operation,
            WireResponse {
                status: 409,
                body: body.clone(),
            },
        );
        assert!(
            matches!(error,Err(ClientError::Refused {message,..}) if message.contains("capture baseline changed"))
        );
        let uncertain = client.accept_response(
            operation,
            WireResponse {
                status: 500,
                body: body.clone(),
            },
        );
        assert!(matches!(
            uncertain,
            Err(ClientError::Status { status: 500, .. })
        ));
        assert!(uncertain
            .as_ref()
            .is_err_and(crate::client::submission::uncertain));
    }
}

#[test]
fn pu_undo_retry_conflict_does_not_disprove_the_lost_requests_effects() {
    let mut client = fixture(1, "applied");
    client.connection.conflicts = 1;
    preview(&mut client).unwrap_or_else(|error| panic!("preview: {error}"));
    assert!(matches!(
        apply(&mut client),
        Err(ClientError::UndoUnconfirmed)
    ));
    assert_eq!(
        client.submit_prompt("new edits"),
        Err(ClientError::UndoUnconfirmed)
    );
    assert!(matches!(
        preview(&mut client),
        Err(ClientError::UndoUnconfirmed)
    ));
    let receipt = apply(&mut client).unwrap_or_else(|error| panic!("reconcile: {error}"));
    assert_eq!(receipt, "fixture journal outcome");
    assert!(client.submissions.undo.uncertain.is_none());
    assert_eq!(client.connection.commits.len(), 3);
    assert!(client
        .connection
        .commits
        .windows(2)
        .all(|calls| calls[0] == calls[1]));

    let mut known_refusal = fixture(0, "applied");
    known_refusal.connection.conflicts = 1;
    preview(&mut known_refusal).unwrap_or_else(|error| panic!("preview: {error}"));
    assert!(matches!(
        apply(&mut known_refusal),
        Err(ClientError::Refused { status: 409, .. })
    ));
    assert!(
        known_refusal.submissions.undo.uncertain.is_none(),
        "a definitive first refusal introduced uncertainty"
    );
}

/// SC-REL-01b: a prompt refused because a crash lost a tool run, and a
/// refused `/reconcile`, show their cause, which names the way out.
#[test]
fn a_prompt_refused_by_a_lost_tool_run_names_reconcile() {
    let client = fixture(0, "applied");
    let body = serde_json::json!({"_tag":"ConflictError","message":"an earlier tool run was lost before its result was recorded; run /reconcile to record it as unknown and continue","resource":"execution"}).to_string().into_bytes();
    for operation in [
        Operation::Session(SessionOperation::Prompt),
        Operation::Session(SessionOperation::Reconcile),
    ] {
        let error = client.accept_response(
            operation,
            WireResponse {
                status: 409,
                body: body.clone(),
            },
        );
        assert!(
            matches!(&error, Err(ClientError::Refused { message, .. }) if message.contains("run /reconcile")),
            "{operation:?}: {error:?}"
        );
    }
}

/// Previews read; only the restore and the cut write. A quit stops a held
/// read, so a preview must never count as a write.
#[test]
fn pu_previews_are_reads_whatever_verb_carries_them() {
    let mut client = fixture(0, "applied");
    let undo = client
        .prepare_file_undo()
        .unwrap_or_else(|error| panic!("undo preview: {error}"));
    assert!(!undo.writes());
    let rewind = client
        .prepare_rewind(1, None)
        .unwrap_or_else(|error| panic!("rewind preview: {error}"));
    assert!(!rewind.writes());
}

/// A lost `/redo apply` reply retries the identical reviewed redo, on the
/// redo route, and only its journal receipt clears the uncertainty.
#[test]
fn a_lost_redo_reply_reconciles_through_the_same_reviewed_redo() {
    let mut client = fixture(2, "applied");
    let summary = redo_preview(&mut client).unwrap_or_else(|error| panic!("preview: {error}"));
    assert!(summary.starts_with("File redo:"), "{summary}");
    assert!(matches!(
        redo_apply(&mut client),
        Err(ClientError::UndoUnconfirmed)
    ));
    assert_eq!(
        client.submit_prompt("new edits"),
        Err(ClientError::UndoUnconfirmed)
    );
    assert!(matches!(
        redo_preview(&mut client),
        Err(ClientError::UndoUnconfirmed)
    ));
    assert!(matches!(
        preview(&mut client),
        Err(ClientError::UndoUnconfirmed)
    ));
    let receipt = redo_apply(&mut client).unwrap_or_else(|error| panic!("reconcile: {error}"));
    assert_eq!(receipt, "fixture journal outcome");
    assert!(client.submissions.undo.uncertain.is_none());
    assert_eq!(
        client.connection.applied,
        [Operation::Session(SessionOperation::Redo); 3]
    );
    assert!(client
        .connection
        .commits
        .windows(2)
        .all(|calls| calls[0] == calls[1]));
}

/// A reviewed undo is never applied as a redo, nor the reverse, and the
/// refusal sends nothing.
#[test]
fn a_reviewed_restore_applies_only_in_its_own_direction() {
    let mut client = fixture(0, "applied");
    assert!(redo_apply(&mut client).is_err());
    preview(&mut client).unwrap_or_else(|error| panic!("preview: {error}"));
    let crossed = redo_apply(&mut client);
    assert!(
        matches!(&crossed, Err(ClientError::Body { reason, .. }) if reason.contains("/undo apply")),
        "{crossed:?}"
    );
    redo_preview(&mut client).unwrap_or_else(|error| panic!("redo preview: {error}"));
    let crossed = apply(&mut client);
    assert!(
        matches!(&crossed, Err(ClientError::Body { reason, .. }) if reason.contains("/redo apply")),
        "{crossed:?}"
    );
    assert!(client.connection.commits.is_empty());
    redo_apply(&mut client).unwrap_or_else(|error| panic!("redo: {error}"));
    assert_eq!(
        client.connection.applied,
        [Operation::Session(SessionOperation::Redo)]
    );
    let redo = client
        .prepare_file_redo()
        .unwrap_or_else(|error| panic!("redo preview: {error}"));
    assert!(!redo.writes());
}
