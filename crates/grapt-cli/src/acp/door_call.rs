//! One `_grapt/api` request, from what the client asked to what it is told.

use serde_json::{json, Value};

use super::door::answer::{Answer, Body};
use super::door::{call, continuation, Call};
use super::wire::Reply;
use super::{AcpService, RpcFault};
use crate::ApiClientError;

/// The least room in a line worth answering in: a part and what carries it.
const MIN_LINE_BYTES: usize = 1_024;

impl AcpService {
    /// Answer one `_grapt/api` request in at most `room` bytes of a line.
    pub(super) async fn door_call(&self, params: Value, room: usize) -> Result<Reply, RpcFault> {
        let Value::Object(params) = params else {
            return Err(RpcFault::invalid_params("params must be an object"));
        };
        if room < MIN_LINE_BYTES {
            return Err(RpcFault::invalid_request(
                "the request id leaves no room for an answer",
            ));
        }
        if let Some(next) = params.get("next") {
            let token = continuation(&params, next)?;
            let id = self.mint_part()?;
            // Under the lock a detach takes, so a closed attachment's answer
            // is neither given nor left behind.
            let sessions = self.sessions.lock().await;
            let mut held = self.door.held.lock().await;
            return held
                .next(token, id, room, |owner| owner.is_current(&sessions))
                .map(Reply::Value)
                .ok_or_else(|| {
                    RpcFault::invalid_params(
                        "`next` is not held: it was already used, expired, or its session was closed",
                    )
                });
        }
        let Call { session, request } = call(&params)?;
        let owner = self.require_session(&session).await?.attachment();
        let _slot = self.door.enter(&session).await?;
        // Nothing may fail for want of an id once the service has acted.
        let id = self.mint_part()?;
        let sent = self
            .client()
            .call(|client| {
                let request = &request;
                async move { client.answer(request).await }
            })
            .await;
        let (status, body) = match sent {
            Ok((status, body)) => (status.as_u16(), body),
            Err(error) => return lost(&error).map(Reply::Value),
        };
        let Some(body) = Body::measured(body) else {
            return Ok(Reply::Value(unread(status)));
        };
        // Kept until the text is given or held, where its own bound counts it.
        let Ok(_converting) = self.door.room_to_convert(&body, room).await else {
            return Ok(Reply::Value(unread(status)));
        };
        let answer = body.answer(status, room);
        // An answer is for the attachment that asked, whole or in parts.
        let sessions = self.sessions.lock().await;
        if !owner.is_current(&sessions) {
            return Ok(Reply::Value(unread(status)));
        }
        match answer {
            Answer::Whole(line) => Ok(Reply::Text(line)),
            Answer::Long(text) => {
                let mut held = self.door.held.lock().await;
                let first = held.begin(owner, status, text, id, room);
                Ok(Reply::Value(first.unwrap_or_else(|| unread(status))))
            }
        }
    }

    fn mint_part(&self) -> Result<String, RpcFault> {
        use grapt_types::IdAuthority as _;
        self.input_ids()
            .map(|ids| format!("part_{}", ids.mint().as_str()))
    }
}

/// What a call that got no whole answer comes to. Only a refusal to connect,
/// or a request that could not be built, proves the service saw nothing.
fn lost(error: &ApiClientError) -> Result<Value, RpcFault> {
    if let Some(status) = error.refused_status() {
        return Ok(unread(status.as_u16()));
    }
    if matches!(error, ApiClientError::PromptBound) {
        return Err(RpcFault::invalid_params(
            "the body is larger than one request may be; nothing was sent",
        ));
    }
    let unsent = match error {
        ApiClientError::Transport(failure) => failure.is_connect(),
        ApiClientError::InvalidEndpoint
        | ApiClientError::Encode
        | ApiClientError::Tls(_)
        | ApiClientError::Build(_)
        | ApiClientError::SessionWire
        | ApiClientError::InvalidIdentity { .. } => true,
        _ => false,
    };
    if unsent {
        return Err(RpcFault::internal(
            "the service could not be reached; nothing was sent",
        ));
    }
    Ok(unknown())
}

/// An answer whose body cannot be given. A refusal is one all the same; what
/// any other status did is not known without what it said.
fn unread(status: u16) -> Value {
    if status >= 400 {
        return json!({"status": status, "body": null});
    }
    unknown()
}

fn unknown() -> Value {
    json!({"status": null, "outcome": "unknown"})
}
