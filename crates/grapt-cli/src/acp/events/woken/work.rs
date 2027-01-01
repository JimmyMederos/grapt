//! Learning that a helper or a background command of a Session has ended.
//!
//! A command's end is a record the service admits to the Session, with its
//! outcome beside it. A helper's record is admitted without an event, so its
//! end is read from what is on the stream: the call that started it names its
//! own new Session and its operation, and that Session's run then ends. A
//! helper that is given more to do has its next operation only once that is
//! claimed, which no result tells of. The wake for one nobody saw start, that
//! kind included, names the operation and says no more than that it has
//! finished. The record's id follows from the operation.
//!
//! Once events were lost, an end of a helper's Session may be a later run's.
//! It is taken for the helper's own only if the run is known to be the one
//! that started it, by its id or by what history has of its first input.
use std::collections::{BTreeMap, VecDeque};

use grapt_types::inbox::{is_wake_input, AGENT_RESULT, AGENT_RESULT_WAKE, SHELL_RESULT};
use grapt_types::SessionId;
use serde_json::Value;

use super::notices::{keep, End, Finished};
use super::{field, Follower};
use crate::acp::events::records::remote;
use crate::acp::prompt_rows::PromptRows;
use crate::acp::{AcpService, RpcFault};
use crate::AdvisoryEvent;
use grapt_client::api::route;

/// How many helpers, and calls that start one, a Session is followed for.
const MAX_HELPERS: usize = 64;

/// How often helpers that may have ended unseen are asked for after one gap,
/// while the service cannot say.
const MAX_LOOKS: u8 = 8;

/// The tool whose result names a new helper's Session and its operation.
const SPAWN: &str = "spawn_agent";

/// Every way the service says a command ended.
const COMMAND_ENDS: [&str; 5] = [EXITED, "signalled", "timed_out", "stopped", "failed"];
const EXITED: &str = "exited";

/// What is known of a helper that is still to be told of.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Trace {
    /// Its end will be the next on the stream.
    Followed,
    /// It may have ended already: the next end may be a later run's.
    Unsure,
    /// It may have been there while events were lost.
    Unseen,
    /// It has ended, as its wake says, but not how.
    Over,
}

/// How a Session began, as far as it was seen.
#[derive(Debug, Default, Clone)]
struct Begun {
    input: Option<String>,
    run: Option<String>,
    /// Whether events were lost since: the next run may be a later one.
    lost: bool,
}

impl Begun {
    /// Whether the end of `run` is that of the run the Session began with. If
    /// either has no name, it is only as the `next` end there was after that.
    fn owns(&self, run: Option<&String>, next: bool) -> bool {
        match (&self.run, run) {
            (Some(own), Some(run)) => own == run,
            _ => next,
        }
    }
}

/// A run of another Session's that ended, by its name if it had one.
struct Ended {
    session: SessionId,
    run: Option<String>,
    end: End,
}

#[derive(Debug, Clone)]
struct Helper {
    session: SessionId,
    operation: String,
    begun: Begun,
    trace: Trace,
}

/// The helpers of one Session that are still to end.
#[derive(Default)]
pub(super) struct Work {
    /// Calls that may start one.
    calls: VecDeque<String>,
    helpers: VecDeque<Helper>,
    /// How other Sessions began: a helper does before the result of the call
    /// that started it is read.
    begun: VecDeque<(SessionId, Begun)>,
    /// Other Sessions whose run ended: a helper may do so before the result
    /// of the call that started it is read.
    ended: VecDeque<Ended>,
    /// How often unseen ones are still to be asked for.
    looks: u8,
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
            let status = named("status").filter(|status| COMMAND_ENDS.contains(status))?;
            let code = metadata.get("exitCode").filter(|_| status == EXITED);
            Some(Finished {
                kind: "command",
                id: task?.to_owned(),
                status: status.to_owned(),
                record: input.to_owned(),
                exit_code: code.and_then(Value::as_i64),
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
        self.looks = MAX_LOOKS;
        for (_, begun) in &mut self.begun {
            begun.lost = true;
        }
        for helper in &mut self.helpers {
            if helper.trace != Trace::Over {
                helper.trace = Trace::Unseen;
            }
        }
    }

    /// Whether `helper` is to be asked for: unless `all` are, only if it is
    /// known to have ended.
    fn due(&self, helper: &Helper, all: bool) -> bool {
        match helper.trace {
            Trace::Followed | Trace::Unsure => false,
            Trace::Unseen => all && self.looks > 0,
            Trace::Over => true,
        }
    }

    pub(super) fn owes(&self) -> bool {
        self.helpers.iter().any(|helper| self.due(helper, true))
    }

    fn trace(&mut self, operation: &str, trace: Trace) {
        for helper in &mut self.helpers {
            if helper.operation == operation {
                helper.trace = trace;
            }
        }
    }

    /// Another Session's `event`: how `child` began, or that a helper ended.
    fn elsewhere(&mut self, child: &SessionId, event: &AdvisoryEvent) -> Option<Finished> {
        let named = |key: &str| {
            let named = event.data().get(key)?.as_str();
            named.filter(|id| !id.is_empty()).map(str::to_owned)
        };
        let at = self.helpers.iter().position(|held| held.session == *child);
        match event.kind() {
            "session.input.admitted" => {
                // A helper is started on a user's input. A synthetic one, as a
                // wake and more to do are, opens a later run.
                let kind = event
                    .data()
                    .get("input")
                    .and_then(|input| input.get("type"));
                let first = kind.and_then(Value::as_str) == Some("user")
                    && !self.begun.iter().any(|(begun, _)| begun == child);
                if at.is_none() && first {
                    let input = named("inputID");
                    let begun = Begun {
                        input,
                        ..Begun::default()
                    };
                    keep(&mut self.begun, (child.clone(), begun), MAX_HELPERS);
                }
                None
            }
            "session.execution.started" => {
                let begun = match at.and_then(|at| self.helpers.get_mut(at)) {
                    Some(held) if held.trace == Trace::Followed => &mut held.begun,
                    Some(_) => return None,
                    None => &mut self.begun.iter_mut().find(|(begun, _)| begun == child)?.1,
                };
                if begun.run.is_none() && !begun.lost {
                    begun.run = named("executionID");
                }
                None
            }
            _ => {
                let (end, run) = (End::told(event)?, named("executionID"));
                let Some(held) = at.and_then(|at| self.helpers.get_mut(at)) else {
                    let session = child.clone();
                    keep(&mut self.ended, Ended { session, run, end }, MAX_HELPERS);
                    return None;
                };
                let next = held.trace == Trace::Followed;
                if !held.begun.owns(run.as_ref(), next) {
                    // Whichever run this was, the helper's own is over.
                    held.trace = Trace::Over;
                    return None;
                }
                let ended = self.helpers.remove(at?)?;
                Some(helper(&ended.operation, Some(&end)))
            }
        }
    }

    /// What `event` tells of work of `session`'s that ended.
    fn see(&mut self, session: &SessionId, event: &AdvisoryEvent) -> Option<Finished> {
        let data = event.data();
        if event.session_id() != Some(session) {
            return self.elsewhere(event.session_id()?, event);
        }
        match event.kind() {
            "session.tool.input.started" => {
                if data.get("name")?.as_str()? == SPAWN {
                    let call = data.get("callID")?.as_str()?.to_owned();
                    keep(&mut self.calls, call, MAX_HELPERS);
                }
                None
            }
            "session.tool.success" | "session.tool.failed" => {
                let call = data.get("callID")?.as_str()?;
                let at = self.calls.iter().position(|started| started == call)?;
                self.calls.remove(at)?;
                let (session, operation) = started(data)?;
                let begun = self.begun.iter().position(|(begun, _)| *begun == session);
                let begun = begun.and_then(|at| self.begun.remove(at));
                let followed = begun.as_ref().is_some_and(|(_, begun)| !begun.lost);
                let begun = begun.map(|(_, begun)| begun).unwrap_or_default();
                // The Session is new: the first run that ended in it is this,
                // unless their names say otherwise.
                let over = || self.ended.iter().filter(|over| over.session == session);
                let owned = |over: &&Ended, next| begun.owns(over.run.as_ref(), next);
                let own = over().find(|over| owned(over, false));
                let own = own.or_else(|| over().next().filter(|over| owned(over, followed)));
                let own = own.map(|own| helper(&operation, Some(&own.end)));
                let trace = match (over().next(), followed) {
                    (Some(_), _) => Trace::Over,
                    (None, true) => Trace::Followed,
                    // Its end may have been lost, and its first input is known
                    // to look for that by.
                    (None, false) if begun.input.is_some() => Trace::Unseen,
                    (None, false) => Trace::Unsure,
                };
                self.ended.retain(|over| over.session != session);
                if own.is_some() {
                    return own;
                }
                let started = Helper {
                    session,
                    operation,
                    begun,
                    trace,
                };
                keep(&mut self.helpers, started, MAX_HELPERS);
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
    /// was seen to start ended is in its own history, and is asked for next.
    fn told(&mut self, finished: Finished) -> Option<Finished> {
        let mut helpers = self.helpers.iter_mut();
        match helpers.find(|held| finished.kind == "helper" && held.operation == finished.id) {
            Some(held) => {
                held.trace = Trace::Over;
                None
            }
            None => Some(finished),
        }
    }
}

impl Follower {
    /// Tell the client of background work `event` shows to have ended, and of
    /// whatever it is still owed.
    pub(super) async fn tell_work(&mut self, service: &AcpService, event: Option<&AdvisoryEvent>) {
        if !service.tells_background() {
            return;
        }
        // Nothing is awaited before the event was read.
        if let Some(finished) = event.and_then(|event| self.work.see(&self.session, event)) {
            self.notices.work_ended(&self.session, finished);
        }
        match event {
            Some(event) => {
                if let Err(fault) = self.read_record(service, event).await {
                    self.untold(service, &fault);
                }
            }
            None => self.look_for_helpers(service, true).await,
        }
        self.tell(service).await;
    }

    /// Send what is owed so far, once the client was told that it has the
    /// Session.
    pub(super) async fn tell(&mut self, service: &AcpService) {
        self.look_for_helpers(service, false).await;
        if !self.notices.waiting() {
            return;
        }
        if let Some(state) = self.attached(service).await {
            if let Err(fault) = self.notices.send(service, &state).await {
                self.untold(service, &fault);
            }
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

    /// Ask the helpers that may have ended unseen whether they have, or only
    /// those that did, unless `all`. One the service cannot tell of is kept,
    /// and asked for again a bounded number of times.
    async fn look_for_helpers(&mut self, service: &AcpService, all: bool) {
        let helpers = self.work.helpers.iter();
        let due: Vec<Helper> = helpers
            .filter(|helper| self.work.due(helper, all))
            .cloned()
            .collect();
        if due.is_empty() {
            return;
        }
        let (mut running, mut unread) = (None, None);
        if due.iter().any(|held| held.trace != Trace::Over) {
            match service.running_turns().await {
                Ok(turns) => running = Some(turns),
                Err(fault) => unread = Some(fault),
            }
        }
        for held in due {
            let (over, own) = (held.trace == Trace::Over, held.begun.run.as_ref());
            match running
                .as_ref()
                .map(|turns| turns.get(held.session.as_str()))
            {
                _ if over => {}
                None => continue,
                // Nothing runs, or a later run does: its own has ended.
                Some(None) => {}
                Some(Some(Some(now))) if own.is_some_and(|own| own != now) => {}
                Some(Some(now)) => {
                    let known = own.is_some() && now.as_ref() == own;
                    let trace = if known {
                        Trace::Followed
                    } else {
                        Trace::Unsure
                    };
                    self.work.trace(&held.operation, trace);
                    continue;
                }
            }
            let end = match service.helper_end(&held).await {
                Err(fault) if !over => {
                    unread = Some(fault);
                    continue;
                }
                end => end.ok().flatten(),
            };
            let operation = &held.operation;
            self.work
                .helpers
                .retain(|held| held.operation != *operation);
            let finished = helper(operation, end.as_ref());
            self.notices.work_ended(&self.session, finished);
        }
        if let Some(fault) = unread {
            if self.work.looks == MAX_LOOKS {
                self.untold(service, &fault);
            }
            self.work.looks = self.work.looks.saturating_sub(1);
        }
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
            match self.work.told(finished) {
                Some(finished) if owed => self.notices.work_ended(&self.session, finished),
                Some(finished) => self.notices.pass_work(&finished),
                None => {}
            }
        }
    }
}

impl AcpService {
    /// How the run that `held` was started for ended, which it has, by what
    /// history has between its first input and the next run's. `None` if that
    /// run cannot be told apart from a later one.
    async fn helper_end(&self, held: &Helper) -> Result<Option<End>, RpcFault> {
        let Some(input) = &held.begun.input else {
            return Ok(None);
        };
        let PromptRows::Rows(rows, later) = self.prompt_rows(&held.session, input).await? else {
            return Ok(None);
        };
        let named = |row: &Value, name: &str| row.get("type").and_then(Value::as_str) == Some(name);
        let next = rows.iter().rposition(|row| named(row, "synthetic"));
        // A wake, and the input that a helper given more to do runs on, are
        // admitted only once no run is left. Any other may have joined this.
        let apart = match next.and_then(|next| rows.get(next)) {
            Some(row) => {
                let source = row.pointer("/metadata/source").and_then(Value::as_str);
                source == Some("agent-followup")
            }
            None => later.is_none_or(|later| later.as_deref().is_some_and(is_wake_input)),
        };
        if !apart {
            return Ok(None);
        }
        let own = rows
            .get(next.map_or(0, |next| next + 1)..)
            .unwrap_or_default();
        let began = own.iter().any(|row| named(row, "assistant"));
        Ok(End::shown(own).or(began.then_some(End::Stopped)))
    }
}

/// The background work whose end a `row` of history records.
pub(super) fn recorded(row: &Value) -> Option<Finished> {
    if row.get("type")?.as_str()? != "synthetic" {
        return None;
    }
    result(row.get("id")?.as_str()?, row.get("metadata"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_command_ends_in_one_of_five_ways_and_only_an_exit_has_a_code() {
        for (status, code) in [
            ("exited", Some(7)),
            ("signalled", None),
            ("timed_out", None),
            ("stopped", None),
            ("failed", None),
        ] {
            let metadata = json!({"kind":"shell_record","taskID":"op_1","status":status,
                "exitCode":7,"durationMs":5});
            let ended = Finished {
                kind: "command",
                id: "op_1".to_owned(),
                status: status.to_owned(),
                record: "msg_shell_result_op_1".to_owned(),
                exit_code: code,
            };
            assert_eq!(
                result("msg_shell_result_op_1", Some(&metadata)),
                Some(ended)
            );
        }
    }

    #[test]
    fn metadata_that_is_not_the_services_own_tells_of_nothing() {
        let shell = |task: Value, status: Value| json!({"kind":"shell_record","taskID":task,"status":status});
        for (input, metadata) in [
            ("msg_shell_result_op_1", Value::Null),
            ("msg_shell_result_op_1", json!("shell_record")),
            (
                "msg_shell_result_op_1",
                json!({"taskID":"op_1","status":"exited"}),
            ),
            ("msg_shell_result_op_1", shell(json!("op_1"), Value::Null)),
            (
                "msg_shell_result_op_1",
                shell(json!("op_1"), json!("running")),
            ),
            (
                "msg_shell_result_op_1",
                shell(json!("op_1"), json!("Exited")),
            ),
            ("msg_shell_result_op_1", shell(json!("op_1"), json!(0))),
            (
                "msg_shell_result_op_1",
                shell(json!("op_2"), json!("exited")),
            ),
            ("msg_shell_result_op_1", shell(json!(1), json!("exited"))),
            ("msg_shell_wake_op_1", shell(json!("op_1"), json!("exited"))),
            (
                "msg_agent_result_wake_sub_1",
                json!({"kind":"agent_result"}),
            ),
            (
                "msg_agent_result_wake_sub_1",
                json!({"kind":"agent_result","subagentOperationID":"sub_2"}),
            ),
        ] {
            assert_eq!(result(input, Some(&metadata)), None, "{metadata}");
        }
        assert_eq!(result("msg_shell_result_op_1", None), None);
        // An exit whose code is unreadable is still an exit.
        let metadata =
            json!({"kind":"shell_record","taskID":"op_1","status":"exited","exitCode":"0"});
        let ended = result("msg_shell_result_op_1", Some(&metadata));
        assert_eq!(ended.map(|ended| ended.exit_code), Some(None));
    }
}
