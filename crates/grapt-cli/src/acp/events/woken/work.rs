//! Learning that a helper or a background command of a Session has ended.
//!
//! A command's end is a record the service admits to the Session, with its
//! outcome beside it. A helper's record is admitted without an event, so its
//! end is read from what is on the stream: the call that started it names its
//! own Session and its operation, and that Session's run then ends. The wake
//! for a helper nobody saw start still names the operation, and says no more
//! than that it has finished. The record's id follows from the operation.
use std::collections::{BTreeMap, VecDeque};

use grapt_types::inbox::{AGENT_RESULT, AGENT_RESULT_WAKE, SHELL_RESULT};
use grapt_types::SessionId;
use serde_json::Value;

use super::notices::{keep, End, Finished};
use super::{field, Follower};
use crate::acp::events::records::{newest_of, remote};
use crate::acp::{AcpService, RpcFault};
use crate::AdvisoryEvent;
use grapt_client::api::route;

/// How many helpers, and calls that start one, a Session is followed for.
const MAX_HELPERS: usize = 64;

/// The tools whose result names a helper's run: a new helper's, and a
/// finished one's that was given more to do.
const SPAWN: &str = "spawn_agent";
const FOLLOWUP: &str = "followup_task";

/// The helpers of one Session that are still to end.
#[derive(Default)]
pub(super) struct Work {
    /// Calls that may start one, and whether it is new.
    calls: VecDeque<(String, bool)>,
    /// Each one's own Session and its operation.
    helpers: VecDeque<(SessionId, String)>,
    /// Other Sessions whose run ended: a helper may do so before the result
    /// of the call that started it is read.
    ended: VecDeque<(SessionId, End)>,
    /// Whether one may have ended unseen.
    unseen: bool,
}

/// The background work whose end the synthetic `input` and its `metadata`
/// tell of. Both must be the service's own words for the same work.
fn result(input: &str, metadata: Option<&Value>) -> Option<Finished> {
    let metadata = metadata?;
    let named = |key: &str| metadata.get(key).and_then(Value::as_str);
    match named("kind")? {
        "shell_record" => {
            let task =
                named("taskID").filter(|task| input.strip_prefix(SHELL_RESULT) == Some(task));
            Some(Finished {
                kind: "command",
                id: task?.to_owned(),
                status: named("status")?.to_owned(),
                record: input.to_owned(),
                exit_code: metadata.get("exitCode").and_then(Value::as_i64),
            })
        }
        "agent_result" => {
            let operation = named("subagentOperationID")
                .filter(|operation| input.strip_prefix(AGENT_RESULT_WAKE) == Some(operation));
            Some(helper(operation?, None))
        }
        _ => None,
    }
}

/// The helper that ran `operation`; without an `end`, how is not known.
fn helper(operation: &str, end: Option<&End>) -> Finished {
    let status = match end {
        Some(End::Answered) => "completed",
        Some(End::Stopped) => "cancelled",
        Some(End::Failed(_)) => "failed",
        None => "finished",
    };
    Finished {
        kind: "helper",
        id: operation.to_owned(),
        status: status.to_owned(),
        record: format!("{AGENT_RESULT}{operation}"),
        exit_code: None,
    }
}

/// The Session and operation that a tool's result names.
fn started(data: &BTreeMap<String, Value>) -> Option<(SessionId, String)> {
    let text = data.get("content")?.pointer("/0/text")?.as_str()?;
    let result: Value = serde_json::from_str(text).ok()?;
    let named = |key: &str| result.get(key)?.as_str();
    Some((
        named("agent_id")?.parse().ok()?,
        named("operation_id")?.to_owned(),
    ))
}

impl Work {
    /// Events were lost.
    pub(super) fn gap(&mut self) {
        self.unseen |= !self.helpers.is_empty();
    }

    /// What `event` tells of work of `session`'s that ended.
    fn see(&mut self, session: &SessionId, event: &AdvisoryEvent) -> Option<Finished> {
        let data = event.data();
        if event.session_id() != Some(session) {
            let (end, child) = (End::told(event)?, event.session_id()?);
            let Some(at) = self.helpers.iter().position(|(helper, _)| helper == child) else {
                keep(&mut self.ended, (child.clone(), end), MAX_HELPERS);
                return None;
            };
            let (_, operation) = self.helpers.remove(at)?;
            return Some(helper(&operation, Some(&end)));
        }
        match event.kind() {
            "session.tool.input.started" => {
                let name = data.get("name")?.as_str()?;
                if matches!(name, SPAWN | FOLLOWUP) {
                    let call = data.get("callID")?.as_str()?.to_owned();
                    keep(&mut self.calls, (call, name == SPAWN), MAX_HELPERS);
                }
                None
            }
            "session.tool.success" | "session.tool.failed" => {
                let call = data.get("callID")?.as_str()?;
                let at = self.calls.iter().position(|(started, _)| started == call)?;
                let (_, new) = self.calls.remove(at)?;
                let (child, operation) = started(data)?;
                let over = self.ended.iter().position(|(over, _)| *over == child);
                // An earlier run's end says nothing of the one just started.
                let over = over.and_then(|at| self.ended.remove(at));
                if let Some((_, end)) = over.filter(|_| new) {
                    return Some(helper(&operation, Some(&end)));
                }
                keep(&mut self.helpers, (child, operation), MAX_HELPERS);
                None
            }
            "session.input.admitted" => {
                let input = data.get("input")?;
                if input.get("type")?.as_str()? != "synthetic" {
                    return None;
                }
                let told = result(
                    data.get("inputID")?.as_str()?,
                    input.pointer("/data/metadata"),
                );
                self.told(told?)
            }
            _ => None,
        }
    }

    /// `finished`, unless more can still be learned of it: how a helper that
    /// was seen to start ended is in its own history.
    fn told(&mut self, finished: Finished) -> Option<Finished> {
        let followed =
            finished.kind == "helper" && self.helpers.iter().any(|(_, held)| *held == finished.id);
        self.unseen |= followed;
        (!followed).then_some(finished)
    }
}

impl Follower {
    /// Tell the client of background work `event` shows to have ended, and of
    /// whatever it is still owed.
    pub(super) async fn tell_work(&mut self, service: &AcpService, event: Option<&AdvisoryEvent>) {
        if !service.tells_background() {
            return;
        }
        self.notices.held = false;
        // Nothing is awaited before the event was read.
        if let Some(finished) = event.and_then(|event| self.work.see(&self.session, event)) {
            self.notices.work_ended(&self.session, finished);
        }
        let told = async {
            self.look_for_helpers(service).await?;
            match event {
                Some(event) => self.read_record(service, event).await,
                None => Ok(()),
            }
        };
        if let Err(fault) = told.await {
            self.untold(service, &fault);
        }
        self.tell(service).await;
    }

    /// Send the notices owed so far, once the client was told that it has the
    /// Session.
    pub(super) async fn tell(&mut self, service: &AcpService) {
        if !self.notices.waiting() || self.attached(service).await.is_none() {
            return;
        }
        if let Err(fault) = self.notices.send(service).await {
            self.untold(service, &fault);
        }
    }

    fn untold(&self, service: &AcpService, fault: &RpcFault) {
        if let Ok(peer) = service.peer() {
            peer.diagnostic(format!(
                "ACP could not tell of all background work on session {}: {}",
                self.session, fault.message
            ));
        }
    }

    /// After a gap, ask the helpers still to end whether they have.
    async fn look_for_helpers(&mut self, service: &AcpService) -> Result<(), RpcFault> {
        if !self.work.unseen {
            return Ok(());
        }
        for (child, operation) in self.work.helpers.clone() {
            match service.client().running_turn(&child).await {
                Ok(None) => {}
                Ok(Some(_)) => continue,
                Err(error) => {
                    // A service that cannot say ends the stream soon as well,
                    // and that asks again.
                    self.work.unseen = false;
                    return Err(remote(error));
                }
            }
            let end = match service.client().get_value(&newest_of(&child)?).await {
                Ok(page) => {
                    let rows = page.get("data").and_then(Value::as_array);
                    let end = End::shown(rows.map(Vec::as_slice).unwrap_or_default());
                    if end.is_none() {
                        // It has yet to begin.
                        continue;
                    }
                    end
                }
                Err(_) => None,
            };
            self.work.helpers.retain(|(_, held)| *held != operation);
            let finished = helper(&operation, end.as_ref());
            self.notices.work_ended(&self.session, finished);
        }
        self.work.unseen = false;
        Ok(())
    }

    /// A command's record reaches a turn without its admission having been
    /// seen here: history has what that said.
    async fn read_record(
        &mut self,
        service: &AcpService,
        event: &AdvisoryEvent,
    ) -> Result<(), RpcFault> {
        if event.kind() != "session.input.promoted" || event.session_id() != Some(&self.session) {
            return Ok(());
        }
        let input = field(event.data(), "inputID")?;
        if !input.starts_with(SHELL_RESULT) || self.notices.told_work(input) {
            return Ok(());
        }
        let request = route::message(&self.session, input).map_err(remote)?;
        let row = service.client().get_value(&request).await.map_err(remote)?;
        if let Some(finished) = row.get("data").and_then(recorded) {
            self.notices.work_ended(&self.session, finished);
        }
        Ok(())
    }

    /// Owe what `rows` of history say ended; without `owed`, it ended before
    /// this client could be told.
    pub(super) fn recall(&mut self, service: &AcpService, rows: Vec<Finished>, owed: bool) {
        if !service.tells_background() {
            return;
        }
        for finished in rows.into_iter().rev() {
            if !owed {
                self.notices.pass_work(&finished);
            } else if let Some(finished) = self.work.told(finished) {
                self.notices.work_ended(&self.session, finished);
            }
        }
    }
}

/// The background work whose end a `row` of history records.
pub(super) fn recorded(row: &Value) -> Option<Finished> {
    if row.get("type")?.as_str()? != "synthetic" {
        return None;
    }
    result(row.get("id")?.as_str()?, row.get("metadata"))
}
