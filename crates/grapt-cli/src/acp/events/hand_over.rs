//! How a prompt comes by the Session's window: a stream of its own, and none of
//! the events of a woken turn whose stream it takes over.
use std::time::Duration;

use serde_json::Value;
use tokio::time::{sleep, timeout, timeout_at, Instant};

use super::remote;
use crate::acp::session_state::AttachedSession;
use crate::acp::window::Lending;
use crate::acp::{AcpService, RpcFault};
use crate::client::AdvisoryStream;
use crate::ApiClientError;

/// How long a prompt takes in all to go from the one stream to the other, both
/// of which already hold its admission when it looks.
const HAND_OVER_WAIT: Duration = Duration::from_secs(5);

fn capacity(error: &ApiClientError) -> bool {
    matches!(error, ApiClientError::Status(status) | ApiClientError::StatusDetail { status, .. }
        | ApiClientError::LocalStatus {status, ..} if *status == http::StatusCode::SERVICE_UNAVAILABLE)
}

impl AcpService {
    /// Subscribe as `state`'s approver for `input`: its permission requests
    /// reach this client as `session/request_permission` once `input` owns the
    /// turn, without holding an earlier turn's approval open while queued.
    /// The stream also holds `state`'s window, which the prompt borrows.
    pub(super) async fn subscribe(
        &self,
        state: &AttachedSession,
        input: &str,
        lending: &mut Lending,
    ) -> Result<Option<AdvisoryStream>, RpcFault> {
        if lending.is_revoked() {
            return Ok(None);
        }
        let open = || self.client().prompt_events(&state.id, input);
        let mut events = match open().await {
            Ok(stream) => stream,
            Err(error) if capacity(&error) => {
                // A woken turn's stream may hold the last permit: that turn is
                // then shown from history rather than keep this prompt out.
                if lending.take_stream().is_some() {
                    lending.missed();
                }
                // Local socket disposal can precede the service returning its permit.
                let retry = async {
                    let mut delay = Duration::from_millis(25);
                    loop {
                        sleep(delay).await;
                        if lending.is_revoked() {
                            return Ok(None);
                        }
                        match open().await {
                            Ok(stream) => return Ok(Some(stream)),
                            Err(error) if capacity(&error) => {
                                delay = (delay * 2).min(Duration::from_millis(200))
                            }
                            Err(error) => return Err(remote(error)),
                        }
                    }
                };
                let Some(stream) = timeout(Duration::from_secs(2), retry)
                    .await
                    .map_err(|_| remote(error))??
                else {
                    return Ok(None);
                };
                stream
            }
            Err(error) => return Err(remote(error)),
        };
        let connected = events.next().await.map_err(remote)?;
        if connected.kind() != "server.connected" {
            return Err(RpcFault::internal("event stream did not establish"));
        }
        if lending.is_revoked() {
            return Ok(None);
        }
        lending.confirm_connected();
        Ok(Some(events))
    }
}

/// Go from the woken turn's stream to the prompt's own without losing or
/// repeating an event. `input` was admitted while both were open, so its
/// admission is on each: `woken` is shown up to there, and `events` is read
/// from there on. False when `events` was not read that far in time: what it
/// holds next may have been shown already, so it is not to be read on.
pub(super) async fn hand_over(
    mut woken: AdvisoryStream,
    events: &mut AdvisoryStream,
    state: &AttachedSession,
    input: &str,
    lending: &mut Lending,
) -> bool {
    let deadline = Instant::now() + HAND_OVER_WAIT;
    let admission = |event: &crate::AdvisoryEvent| {
        event.kind() == "session.input.admitted"
            && event.session_id() == Some(&state.id)
            && event.data().get("inputID").and_then(Value::as_str) == Some(input)
    };
    loop {
        let shown = match timeout_at(deadline, woken.next()).await {
            Ok(Ok(event)) if admission(&event) => break,
            Ok(Ok(event)) => timeout_at(deadline, lending.see(&event)).await.is_ok(),
            Ok(Err(_)) | Err(_) => false,
        };
        if !shown {
            lending.missed();
            break;
        }
    }
    drop(woken);
    loop {
        match timeout_at(deadline, events.next()).await {
            Ok(Ok(event)) if admission(&event) => return true,
            // Of work that ended, all that a broken `woken` did not tell.
            Ok(Ok(event)) => {
                let _told = timeout_at(deadline, lending.work(&event)).await;
            }
            Ok(Err(_)) | Err(_) => {
                lending.missed();
                return false;
            }
        }
    }
}
