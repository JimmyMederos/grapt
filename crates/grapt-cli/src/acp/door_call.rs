//! One `_grapt/api` request, from what the client asked to what it is told.

use serde_json::{json, Value};

use super::door::answer::Answer;
use super::door::{call, continuation, Call};
use super::{AcpService, RpcFault};
use crate::ApiClientError;

/// The least room in a line worth answering in: a part and what carries it.
const MIN_LINE_BYTES: usize = 1_024;

impl AcpService {
    /// Answer one `_grapt/api` request in at most `room` bytes of a line.
    pub(super) async fn door_call(&self, params: Value, room: usize) -> Result<Value, RpcFault> {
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
            let mut held = self.door.held.lock().await;
            return held.next(token, id, room).ok_or_else(|| {
                RpcFault::invalid_params(
                    "`next` is not held: it was already used, expired, or its session was closed",
                )
            });
        }
        let Call { session, request } = call(&params)?;
        self.require_session(&session).await?;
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
            Err(error) => return lost(&error),
        };
        match Answer::read(status, body, room) {
            Answer::Whole(value) => Ok(value),
            Answer::Long(text) => {
                // Under the lock a detach takes, so nothing is held past it.
                let sessions = self.sessions.lock().await;
                if !sessions.contains_key(&session) {
                    return Ok(unknown());
                }
                let mut held = self.door.held.lock().await;
                Ok(held
                    .begin(session, status, text, id, room)
                    .unwrap_or_else(unknown))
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
        return Ok(json!({"status": status.as_u16(), "body": null}));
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

fn unknown() -> Value {
    json!({"status": null, "outcome": "unknown"})
}
