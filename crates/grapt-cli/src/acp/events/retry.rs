//! Whether the service discarded a provider attempt during this prompt: the
//! witness that lets backfill restart a block history rewrote.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;

use super::PromptEvents;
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
    /// Before settling from history, read the frames the new stream already
    /// holds, without waiting for more: a retry it reported explains history
    /// that rewrote a block the client received from the discarded attempt.
    pub(super) async fn witness_queued(
        &mut self,
        state: &AttachedSession,
        events: &mut AdvisoryStream,
    ) {
        for _ in 0..MAX_QUEUED_WITNESS_FRAMES {
            let Ok(Ok(event)) = tokio::time::timeout(Duration::ZERO, events.next()).await else {
                return;
            };
            if event.session_id() == Some(&state.id)
                && event.kind() == "session.status"
                && is_attempt_retry(event.data())
            {
                self.delivery.witness_retry();
            }
        }
    }
}
