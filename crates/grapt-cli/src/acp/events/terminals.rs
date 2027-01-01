//! Prompt completion from a live terminal or bounded durable history.
use super::*;
use grapt_types::attempt::ExecutionId;
use grapt_types::inbox::is_wake_input;
use grapt_types::SessionId;

impl PromptEvents {
    /// Follow a `session.input.promoted` event for another input. Only a
    /// user's input takes the run from this prompt, and a wake shows that it
    /// ended unseen; mail and other synthetic inputs continue its turn. Each
    /// event is classified by its own input, never by the newest history:
    /// output this prompt is still owed may lie between an older promotion and
    /// a later user's. An input promoted before this one (a replacement stream
    /// can still carry its event) takes nothing from it: only a row after this
    /// prompt's does.
    pub(super) async fn joined(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        data: &BTreeMap<String, Value>,
    ) -> Result<Option<Value>, RpcFault> {
        let promoted = field(data, "inputID")?;
        if !(is_wake_input(promoted) || service.promoted_user(state, promoted).await?)
            || !matches!(
                service.promotion_state(state, input).await?,
                PromotionState::Superseded(_)
            )
        {
            return Ok(None);
        }
        self.strayed = true;
        self.settle_superseded(service, state, input)
            .await
            .map(Some)
    }

    /// This prompt's outcome once a later user input (perhaps another
    /// client's) has joined its run. The boundary that promoted the later
    /// input came after this prompt's last Step settled, so what this prompt
    /// answered is complete and durable; what the run does next, approvals
    /// and stops included, is the later prompt's. Live and after a gap the
    /// outcome is read from the same durable rows: see [`settled_stop`].
    pub(super) async fn settle_superseded(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
    ) -> Result<Value, RpcFault> {
        let (usage, stopped) = (self.live.usage.take(), self.turn.stop_confirmed());
        service
            .settled_response(state, input, usage, &mut self.live.delivery, stopped)
            .await
    }

    /// Settle an idle session from one bounded history read, scoping queued
    /// retry evidence to this prompt when a successor user input followed it.
    pub(super) async fn settle_idle(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        events: &mut AdvisoryStream,
    ) -> Result<Value, RpcFault> {
        let (rows, superseded) = match service.prompt_rows(&state.id, input).await? {
            PromptRows::Rows(rows, superseded) => (rows, superseded),
            PromptRows::Queued(id, text) => {
                service.update(state, notice_update(&id, &text)).await?;
                return Ok(json!({"stopReason": "end_turn", "_meta": {}}));
            }
        };
        match superseded {
            Some(ref next_user) => {
                self.witness_queued_superseded(state, next_user.as_deref(), events)
                    .await;
            }
            None => self.witness_queued(state, events).await,
        }
        if self.live.delivery.had_gap() {
            service
                .send_owed(state, &rows, &mut self.live.delivery)
                .await?;
        }
        let stop = settled_stop(&rows, superseded.is_some(), self.turn.stop_confirmed())?;
        let mut response = json!({"stopReason": stop, "_meta": {}});
        if let Some(value) = self.live.usage.take().filter(|_| stop != "cancelled") {
            response["usage"] = value;
        }
        Ok(response)
    }

    pub(super) async fn failed(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        data: &BTreeMap<String, Value>,
    ) -> Result<Option<Value>, RpcFault> {
        service
            .backfill(state, input, &mut self.live.delivery)
            .await?;
        let error_type = data
            .get("error")
            .and_then(|value| value.get("type"))
            .and_then(Value::as_str);
        if let Some(stop) = failure_stop(error_type) {
            if stop == "cancelled" {
                return Ok(Some(json!({"stopReason": stop, "_meta": {}})));
            }
            return service
                .terminal_response(
                    state,
                    self.live.assistant.as_deref(),
                    self.live.usage.take(),
                    stop,
                )
                .await
                .map(Some);
        }
        let error = data
            .get("error")
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("prompt execution failed");
        Err(RpcFault::internal(error))
    }

    /// Adopt a prompt whose promotion landed in dropped frames, delivering its
    /// notices, recovering pending permissions, and capturing the active
    /// execution id so later terminals can be distinguished from earlier runs.
    pub(super) async fn adopt_active(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        notices: Vec<(String, String)>,
        events: &mut AdvisoryStream,
    ) -> Result<Option<Value>, RpcFault> {
        self.started = true;
        self.live.delivery.gap();
        for (id, text) in notices {
            service.update(state, notice_update(&id, &text)).await?;
        }
        if let Some(result) = self.recover_owned(service, state, input, events).await? {
            return Ok(Some(result));
        }
        match service.active_execution(state).await? {
            None => self
                .settle_idle(service, state, input, events)
                .await
                .map(Some),
            Some(exec_id) => {
                self.adopted_execution = Some(exec_id);
                Ok(None)
            }
        }
    }

    /// After adopting a prompt from history during rebind, the replacement
    /// stream may still carry a buffered terminal from an earlier run. Confirm
    /// by execution identity, live state, and durable history so buffered
    /// earlier terminals never settle this prompt and genuine terminals are
    /// never discarded if a later prompt enters preparation.
    pub(super) async fn adopted_terminal(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        event: &crate::AdvisoryEvent,
        events: &mut AdvisoryStream,
    ) -> Result<Option<Value>, RpcFault> {
        let event_exec = event.data().get("executionID").and_then(Value::as_str);
        let adopted = self.adopted_execution.clone().flatten();
        if event_exec.is_some() && adopted.as_deref() == event_exec {
            self.adopted_execution = None;
            return match event.kind() {
                "session.execution.interrupted" => {
                    service
                        .backfill(state, input, &mut self.live.delivery)
                        .await?;
                    Ok(Some(cancelled()))
                }
                "session.execution.failed" => {
                    self.failed(service, state, input, event.data()).await
                }
                _ => {
                    self.live.delivery.gap();
                    let stopped = self.turn.stop_confirmed();
                    service
                        .settled_response(
                            state,
                            input,
                            self.live.usage.take(),
                            &mut self.live.delivery,
                            stopped,
                        )
                        .await
                        .map(Some)
                }
            };
        }
        match service.active_execution(state).await? {
            None => {}
            Some(current) if adopted.is_some() && current != adopted => {}
            Some(_) => {
                return match service.promotion_state(state, input).await? {
                    PromotionState::Superseded(next_user) => {
                        self.adopted_execution = None;
                        self.live.delivery.gap();
                        self.witness_queued_superseded(state, next_user.as_deref(), events)
                            .await;
                        self.settle_superseded(service, state, input)
                            .await
                            .map(Some)
                    }
                    PromotionState::Active(_) | PromotionState::Queued => {
                        if let PromptRows::Rows(rows, superseded) =
                            service.prompt_rows(&state.id, input).await?
                        {
                            if rows_terminal(&rows) {
                                self.adopted_execution = None;
                                self.live.delivery.gap();
                                if self.live.delivery.had_gap() {
                                    service
                                        .send_owed(state, &rows, &mut self.live.delivery)
                                        .await?;
                                }
                                let stop = settled_stop(
                                    &rows,
                                    superseded.is_some(),
                                    self.turn.stop_confirmed(),
                                )?;
                                let mut response = json!({"stopReason": stop, "_meta": {}});
                                if let Some(value) =
                                    self.live.usage.take().filter(|_| stop != "cancelled")
                                {
                                    response["usage"] = value;
                                }
                                return Ok(Some(response));
                            }
                        }
                        Ok(None)
                    }
                };
            }
        }
        self.adopted_execution = None;
        self.live.delivery.gap();
        let stopped = self.turn.stop_confirmed();
        service
            .settled_response(
                state,
                input,
                self.live.usage.take(),
                &mut self.live.delivery,
                stopped,
            )
            .await
            .map(Some)
    }
}

/// How a prompt ended, from its own rows (newest first) as durable history
/// holds them: its newest Step's failure, error or finish. `superseded` says
/// a later user input followed it; `stopped`, that a stop of its own input
/// was confirmed.
///
/// Neither a stop nor its absence changes an answer the rows hold: a Step
/// the stop cut short records that itself, and a stop that arrived after the
/// answer ended changed nothing. Only a prompt a later user input followed
/// before it had any answer of its own ends by its stop: cancelled if one of
/// it was confirmed, else answered in the later prompt's turn it joined.
pub(super) fn settled_stop(
    rows: &[Value],
    superseded: bool,
    stopped: bool,
) -> Result<&'static str, RpcFault> {
    let Some(answer) = rows.iter().find(|message| {
        execution_failure(message).is_some()
            || message.get("type").and_then(Value::as_str) == Some("assistant")
    }) else {
        return match (superseded, stopped) {
            (true, true) => Ok("cancelled"),
            (true, false) => Ok("end_turn"),
            (false, _) => Err(RpcFault::internal(
                "prompt settled without an assistant result",
            )),
        };
    };
    if let Some(message) = execution_failure(answer) {
        return Err(RpcFault::internal(message));
    }
    match answer.get("error") {
        Some(error) => failure_stop(error.get("type").and_then(Value::as_str)).ok_or_else(|| {
            RpcFault::internal(
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("prompt execution failed"),
            )
        }),
        None => Ok(finish_stop(
            answer.get("finish").and_then(Value::as_str),
            "end_turn",
        )),
    }
}

/// Whether `rows` (newest first) already holds a terminal outcome for this
/// prompt (an execution failure, an assistant error, or a non-tool-call finish).
fn rows_terminal(rows: &[Value]) -> bool {
    rows.iter().find_map(|row| {
        if execution_failure(row).is_some() {
            return Some(true);
        }
        if row.get("type").and_then(Value::as_str) != Some("assistant") {
            return None;
        }
        if row.get("error").is_some() {
            return Some(true);
        }
        Some(
            row.get("finish")
                .and_then(Value::as_str)
                .is_some_and(|finish| finish != "tool-calls"),
        )
    }) == Some(true)
}

impl AcpService {
    /// Whether `state.id` is active in the live registry, and its execution id
    /// if reported. `None` means the session is idle.
    pub(super) async fn active_execution(
        &self,
        state: &AttachedSession,
    ) -> Result<Option<Option<String>>, RpcFault> {
        Ok(self.running_turns().await?.remove(state.id.as_str()))
    }

    /// The Sessions that run a turn, each with its execution id if reported.
    /// An answer that is not wholly understood is none: what it leaves out may
    /// run.
    pub(super) async fn running_turns(&self) -> Result<BTreeMap<String, Option<String>>, RpcFault> {
        let response = self
            .client()
            .get_value(
                &route::to(Operation::Session(SessionOperation::Active), None).map_err(remote)?,
            )
            .await
            .map_err(remote)?;
        let malformed = || RpcFault::internal("active Sessions response is malformed");
        let active = response.get("data").and_then(Value::as_object);
        let mut running = BTreeMap::new();
        for (session, entry) in active.ok_or_else(malformed)? {
            let runs = entry.get("type").and_then(Value::as_str) == Some("running");
            if !runs || session.parse::<SessionId>().is_err() {
                return Err(malformed());
            }
            match entry.get("executionID") {
                None => running.insert(session.clone(), None),
                Some(Value::String(execution)) => {
                    let execution = ExecutionId::new(execution.as_str()).ok_or_else(malformed)?;
                    running.insert(session.clone(), Some(execution.as_str().to_owned()))
                }
                // Parked on a background command: no turn is running.
                Some(Value::Null) => None,
                Some(_) => return Err(malformed()),
            };
        }
        Ok(running)
    }

    pub(super) async fn terminal_response(
        &self,
        state: &AttachedSession,
        assistant: Option<&str>,
        usage: Option<Value>,
        fallback: &'static str,
    ) -> Result<Value, RpcFault> {
        let context = self.timing.context(state.id.clone());
        drop(context.span(grapt_types::timing::TimingStage::AcpTerminal));
        let finish = if let Some(assistant) = assistant {
            let _fetch = context.span(grapt_types::timing::TimingStage::AcpFinalGet);
            let response = self
                .client()
                .get_value(&route::message(&state.id, assistant).map_err(remote)?)
                .await
                .map_err(remote)?;
            response
                .get("data")
                .and_then(|value| value.get("finish"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };
        let stop = finish_stop(finish.as_deref(), fallback);
        let mut response = json!({"stopReason": stop, "_meta": {}});
        if let Some(value) = usage {
            response["usage"] = value;
        }
        Ok(response)
    }

    /// The prompt's outcome read from durable history, after a gap in the
    /// stream or once a later user input has taken its run: the client is
    /// first sent what a gap left owed, then [`settled_stop`] reads the
    /// outcome from the prompt's own rows.
    pub(super) async fn settled_response(
        &self,
        state: &AttachedSession,
        input: &str,
        usage: Option<Value>,
        delivery: &mut crate::acp::delivery::Delivery,
        stopped: bool,
    ) -> Result<Value, RpcFault> {
        let (rows, superseded) = match self.prompt_rows(&state.id, input).await? {
            PromptRows::Rows(rows, superseded) => (rows, superseded),
            PromptRows::Queued(id, text) => {
                self.update(state, notice_update(&id, &text)).await?;
                return Ok(json!({"stopReason": "end_turn", "_meta": {}}));
            }
        };
        if delivery.had_gap() {
            self.send_owed(state, &rows, delivery).await?;
        }
        let stop = settled_stop(&rows, superseded.is_some(), stopped)?;
        let mut response = json!({"stopReason": stop, "_meta": {}});
        if let Some(value) = usage.filter(|_| stop != "cancelled") {
            response["usage"] = value;
        }
        Ok(response)
    }

    /// Whether `input`, which a promotion event names, is a user's input.
    pub(super) async fn promoted_user(
        &self,
        state: &AttachedSession,
        input: &str,
    ) -> Result<bool, RpcFault> {
        let response = self
            .client()
            .get_value(&route::message(&state.id, input).map_err(remote)?)
            .await
            .map_err(remote)?;
        Ok(response.pointer("/data/type").and_then(Value::as_str) == Some("user"))
    }
}

#[cfg(test)]
mod tests {
    use super::settled_stop;
    use serde_json::json;

    /// Live and after a gap a superseded prompt ends the same way: by what
    /// its own rows hold, and by a confirmed stop only when it has no answer.
    #[test]
    fn a_superseded_prompt_ends_by_its_own_rows_and_never_by_a_late_stop() {
        let answered = json!({"type":"assistant","id":"msg_a","finish":"stop"});
        let cut = json!({"type":"assistant","id":"msg_a","error":{"type":"aborted","message":"x"}});
        let long = json!({"type":"assistant","id":"msg_a","finish":"length"});
        for (rows, superseded, stopped, expected) in [
            (vec![], true, false, "end_turn"),
            (vec![], true, true, "cancelled"),
            (vec![answered.clone()], true, true, "end_turn"),
            (vec![answered], false, true, "end_turn"),
            (vec![long], true, true, "max_tokens"),
            (vec![cut.clone()], true, false, "cancelled"),
            (vec![cut], false, false, "cancelled"),
        ] {
            assert_eq!(
                settled_stop(&rows, superseded, stopped).ok(),
                Some(expected),
                "{rows:?} superseded={superseded} stopped={stopped}"
            );
        }
        assert!(settled_stop(&[], false, true).is_err());
        let failed = json!({"type":"system","id":"msg_f","metadata":{"executionFailure":true},
            "text":"Execution failed: boom"});
        assert!(settled_stop(&[failed], true, false).is_err());
    }
}
