//! Whether the service discarded a provider attempt during this prompt: the
//! witness that lets backfill restart a block history rewrote.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;

use super::PromptEvents;
use crate::acp::delivery::Delivery;
use crate::acp::session_state::AttachedSession;
use crate::client::AdvisoryStream;

/// The retry reasons that follow a failed provider attempt, whose open blocks
/// the service discarded. A provider slot, local capacity or context
/// preparation wait discards no provider output.
const PROVIDER_ATTEMPT_RETRIES: [&str; 5] = [
    "rate_limited",
    "provider_unavailable",
    "credential_refreshed",
    "transport",
    "retrying",
];

/// The most already-arrived frames a settling rebind reads for a retry report.
const MAX_QUEUED_WITNESS_FRAMES: usize = 256;

/// A `session.status` reporting a retry of a failed provider attempt.
pub(super) fn is_attempt_retry(data: &BTreeMap<String, Value>) -> bool {
    data.get("status").is_some_and(|status| {
        status.get("type").and_then(Value::as_str) == Some("retry")
            && status.get("attempt").and_then(Value::as_u64) > Some(0)
            && status
                .pointer("/action/reason")
                .and_then(Value::as_str)
                .is_some_and(|reason| PROVIDER_ATTEMPT_RETRIES.contains(&reason))
    })
}

impl PromptEvents {
    /// Whether the block `data` starts is one the client already holds text of.
    fn holds(&self, data: &BTreeMap<String, Value>, kind: &'static str) -> bool {
        Delivery::live_key(data, kind).is_ok_and(|key| self.live.delivery.holds_text(&key))
    }

    /// Before settling from history, read the frames the new stream already
    /// holds, without waiting for more. A retry it reported, or a block it
    /// starts again that the client already holds, explains history that
    /// rewrote that block after the discarded attempt.
    pub(super) async fn witness_queued(
        &mut self,
        state: &AttachedSession,
        events: &mut AdvisoryStream,
    ) {
        for _ in 0..MAX_QUEUED_WITNESS_FRAMES {
            let Ok(Ok(event)) = tokio::time::timeout(Duration::ZERO, events.next()).await else {
                return;
            };
            if event.session_id() != Some(&state.id) {
                continue;
            }
            match event.kind() {
                "session.execution.succeeded"
                | "session.execution.interrupted"
                | "session.execution.failed" => return,
                "session.status" if is_attempt_retry(event.data()) => {
                    self.live.delivery.witness_retry();
                }
                "session.text.started" if self.holds(event.data(), "agent_message_chunk") => {
                    self.live.delivery.witness_retry();
                }
                "session.reasoning.started" if self.holds(event.data(), "agent_thought_chunk") => {
                    self.live.delivery.witness_retry();
                }
                _ => {}
            }
        }
    }

    /// Before settling a superseded prompt from history, read queued frames
    /// strictly belonging to this prompt: restarts of blocks it already
    /// delivered, or an attempt retry confirmed to precede `next_user`'s
    /// promotion (so a later prompt's retry never excuses this prompt's prefix).
    pub(super) async fn witness_queued_superseded(
        &mut self,
        state: &AttachedSession,
        next_user: Option<&str>,
        events: &mut AdvisoryStream,
    ) {
        let mut pending_status_retry = false;
        let mut saw_terminal = false;
        for _ in 0..MAX_QUEUED_WITNESS_FRAMES {
            let Ok(Ok(event)) = tokio::time::timeout(Duration::ZERO, events.next()).await else {
                return;
            };
            if event.session_id() != Some(&state.id) {
                continue;
            }
            match event.kind() {
                "session.input.promoted"
                    if next_user.is_some()
                        && event.data().get("inputID").and_then(Value::as_str) == next_user =>
                {
                    if pending_status_retry {
                        self.live.delivery.witness_retry();
                    }
                    return;
                }
                "session.execution.succeeded"
                | "session.execution.interrupted"
                | "session.execution.failed" => {
                    saw_terminal = true;
                }
                "session.status"
                    if next_user.is_some() && !saw_terminal && is_attempt_retry(event.data()) =>
                {
                    pending_status_retry = true;
                }
                "session.text.started" if self.holds(event.data(), "agent_message_chunk") => {
                    self.live.delivery.witness_retry();
                }
                "session.reasoning.started" if self.holds(event.data(), "agent_thought_chunk") => {
                    self.live.delivery.witness_retry();
                }
                _ => {}
            }
        }
    }
}
