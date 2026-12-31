//! What a client that asked for it is told beside its Session's updates: that
//! a background turn is over, and that background work has ended.
//!
//! A notice is owed before it is sent, and owed once: one that a borrowed
//! window cut off goes out with the next event, and one that both streams of a
//! hand-over or a later look at history name again is not repeated.
use std::collections::VecDeque;

use grapt_types::SessionId;
use serde_json::{json, Value};

use crate::acp::events::records::{execution_failure, failure_stop};
use crate::acp::events::undelivered;
use crate::acp::wire::{BACKGROUND_TURN_ENDED, BACKGROUND_WORK_ENDED};
use crate::acp::{AcpService, RpcFault};
use crate::AdvisoryEvent;

/// How many notices of one Session are remembered as told, and how many may
/// wait to be sent. A repeat follows closely on what it repeats.
const MAX_REMEMBERED: usize = 1_024;

/// How much of a failure's message goes along, far within one frame. The
/// update before the notice has all of it.
const MAX_ERROR_CHARS: usize = 4_096;

/// Add `item` to `queue`, which holds the newest `most`.
pub(super) fn keep<T>(queue: &mut VecDeque<T>, item: T, most: usize) {
    if queue.len() >= most {
        queue.pop_front();
    }
    queue.push_back(item);
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum End {
    Answered,
    Stopped,
    Failed(Option<String>),
}

impl End {
    fn failed(error: Option<&Value>) -> Self {
        let field = |name| error.and_then(|error| error.get(name)?.as_str());
        match failure_stop(field("type")) {
            Some("cancelled") => Self::Stopped,
            Some(_) | None => Self::Failed(field("message").map(str::to_owned)),
        }
    }

    /// What a `session.execution.*` terminal says; `None` for any other event.
    pub(super) fn told(event: &AdvisoryEvent) -> Option<Self> {
        match event.kind() {
            "session.execution.succeeded" => Some(Self::Answered),
            "session.execution.interrupted" => Some(Self::Stopped),
            "session.execution.failed" => Some(Self::failed(event.data().get("error"))),
            _ => None,
        }
    }

    /// What a turn's `rows`, newest first, show of its end. `None` when its
    /// last Step neither answered nor failed.
    pub(super) fn shown(rows: &[Value]) -> Option<Self> {
        rows.iter().find_map(|row| {
            if let Some(message) = execution_failure(row) {
                return Some(Some(Self::Failed(Some(message.to_owned()))));
            }
            if row.get("type").and_then(Value::as_str) != Some("assistant") {
                return None;
            }
            if let Some(error) = row.get("error").filter(|error| !error.is_null()) {
                return Some(Some(Self::failed(Some(error))));
            }
            let finish = row.get("finish").and_then(Value::as_str);
            Some(
                finish
                    .filter(|finish| *finish != "tool-calls")
                    .map(|_| Self::Answered),
            )
        })?
    }
}

/// A helper or background command that ended.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Finished {
    pub(super) kind: &'static str,
    pub(super) id: String,
    pub(super) status: String,
    /// The input that records the result for the Session.
    pub(super) record: String,
    pub(super) exit_code: Option<i64>,
}

#[derive(Default)]
pub(super) struct Notices {
    owed: VecDeque<(&'static str, Value)>,
    told: VecDeque<(&'static str, String)>,
    /// Whether an update that goes ahead of them is still to be sent.
    pub(super) held: bool,
}

impl Notices {
    /// Whether `method` was not yet told of `input`; from here on it was.
    fn first(&mut self, method: &'static str, input: &str) -> bool {
        let first = !self
            .told
            .iter()
            .any(|(told, of)| *told == method && of == input);
        if first {
            keep(&mut self.told, (method, input.to_owned()), MAX_REMEMBERED);
        }
        first
    }

    pub(super) fn told_work(&self, record: &str) -> bool {
        self.told
            .iter()
            .any(|(told, of)| *told == BACKGROUND_WORK_ENDED && of == record)
    }

    /// What ended before this client could be owed it.
    pub(super) fn pass_work(&mut self, finished: &Finished) {
        let _known = self.first(BACKGROUND_WORK_ENDED, &finished.record);
    }

    pub(super) fn work_ended(&mut self, session: &SessionId, finished: Finished) {
        if !self.first(BACKGROUND_WORK_ENDED, &finished.record) {
            return;
        }
        let mut notice = json!({
            "sessionId": session.as_str(),
            "kind": finished.kind,
            "id": finished.id,
            "status": finished.status,
            "inputId": finished.record,
        });
        if let Some(code) = finished.exit_code {
            notice["exitCode"] = code.into();
        }
        keep(
            &mut self.owed,
            (BACKGROUND_WORK_ENDED, notice),
            MAX_REMEMBERED,
        );
    }

    /// The turn that `input` opened is over, and all of it was sent.
    pub(super) fn turn_ended(&mut self, session: &SessionId, input: &str, end: End) {
        if !self.first(BACKGROUND_TURN_ENDED, input) {
            return;
        }
        let (stop, error) = match end {
            End::Answered => ("end_turn", None),
            End::Stopped => ("cancelled", None),
            End::Failed(error) => ("failed", error),
        };
        let mut notice = json!({
            "sessionId": session.as_str(),
            "inputId": input,
            "stopReason": stop,
        });
        if let Some(error) = error {
            let error: String = error.chars().take(MAX_ERROR_CHARS).collect();
            notice["error"] = error.into();
        }
        keep(
            &mut self.owed,
            (BACKGROUND_TURN_ENDED, notice),
            MAX_REMEMBERED,
        );
    }

    /// Whether there is something to send, and nothing to go ahead of it.
    pub(super) fn waiting(&self) -> bool {
        !(self.held || self.owed.is_empty())
    }

    /// Send what is owed, in order. Dropped while the client takes no more in,
    /// it has sent a notice or still owes it.
    pub(super) async fn send(&mut self, service: &AcpService) -> Result<(), RpcFault> {
        while self.waiting() {
            let room = service.room().await?;
            if let Some((method, notice)) = self.owed.pop_front() {
                room.notify(method, notice).await.map_err(undelivered)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_tells_an_answer_a_stop_and_a_failure_apart() {
        let answer = |finish: &str| json!({"type":"assistant","id":"msg_a","finish":finish});
        let error = |kind: &str| json!({"type":"assistant","error":{"type":kind,"message":"no"}});
        let failed = json!({"type":"system","metadata":{"executionFailure":true},
            "text":"Execution failed: boom"});
        for (rows, expected) in [
            (vec![], None),
            (vec![answer("tool-calls"), answer("stop")], None),
            (vec![answer("length")], Some(End::Answered)),
            (vec![error("aborted")], Some(End::Stopped)),
            (
                vec![error("provider.error")],
                Some(End::Failed(Some("no".into()))),
            ),
            (
                vec![failed, answer("stop")],
                Some(End::Failed(Some("boom".into()))),
            ),
        ] {
            assert_eq!(End::shown(&rows), expected, "{rows:?}");
        }
    }

    #[test]
    fn what_is_remembered_and_owed_stays_bounded() -> Result<(), Box<dyn std::error::Error>> {
        let (mut notices, session) = (Notices::default(), "ses_1".parse()?);
        for n in 0..MAX_REMEMBERED + 10 {
            for _ in 0..2 {
                notices.turn_ended(&session, &format!("msg_shell_wake_{n}"), End::Answered);
            }
        }
        assert_eq!(notices.owed.len(), MAX_REMEMBERED);
        assert_eq!(notices.told.len(), MAX_REMEMBERED);
        Ok(())
    }
}
