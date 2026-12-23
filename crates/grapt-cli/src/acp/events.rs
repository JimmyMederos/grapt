//! Durable event projection, prompt terminals, permission callbacks, and replay.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use super::content;
use super::delivery::Delivery;
use super::prompt_rows::PromptRows;
use super::session_state::AttachedSession;
use super::turns::{PromptIntent, Turn};
use super::window::Lending;
use super::{AcpService, RpcFault};
use crate::client::AdvisoryStream;
use crate::ApiClientError;
use grapt_client::api::route;
use grapt_client::contract::{Operation, SessionOperation};
use grapt_client::wire::PermissionWireId;

mod admission;
mod permissions;
mod records;
mod retry;
mod terminals;
mod tools;

#[cfg(test)]
use records::queued_notice;
use records::{
    execution_failure, failure_stop, finish_stop, mcp_notice, notice_update, queued_text,
    usage_value,
};
pub(super) use records::{newest_history, remote, settle_page, SettlePage, MAX_SETTLE_PAGES};

/// Stream rebinds allowed in a row without an event for the prompt's
/// Session. A rebind that delivers nothing is either a silent turn (one idle
/// allowance each) or a server that keeps ending streams at once.
const MAX_QUIET_REBINDS: u8 = 32;

/// How long a cancelled turn still waits for the client's answer to its
/// open permission request, which ACP requires the client to send.
const CANCELLED_PERMISSION_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// What `/compact` answers: the request is durable, and it runs in the next
/// input's first Step (docs/coding-quality/COMPACT-COMMAND.md, option iii).
pub(crate) const COMPACT_NOTICE: &str = "Compaction will run before your next message.";

/// What a client sees where a retried attempt starts its text again.
const RESTARTED_NOTICE: &str = "\n\n[The provider retried; the response restarts here.]\n\n";

/// `/compact`, optionally followed by instructions for this summary.
fn is_compact(text: &str) -> bool {
    let text = text.trim();
    text == "/compact" || text.starts_with("/compact ")
}

#[derive(Debug, Default)]
struct ToolState {
    name: String,
    input: Value,
}

fn capacity(error: &ApiClientError) -> bool {
    matches!(error, ApiClientError::Status(status) | ApiClientError::StatusDetail { status, .. }
        | ApiClientError::LocalStatus {status, ..} if *status == http::StatusCode::SERVICE_UNAVAILABLE)
}

fn cancelled() -> Value {
    json!({"stopReason": "cancelled", "_meta": {}})
}

struct PromptEvents {
    turn: Turn,
    started: bool,
    adopted_execution: Option<Option<String>>,
    assistant: Option<String>,
    tools: BTreeMap<String, ToolState>,
    asked: BTreeSet<PermissionWireId>,
    usage: Option<Value>,
    quiet_rebinds: u8,
    delivery: Delivery,
}

impl PromptEvents {
    fn new(turn: Turn) -> Self {
        Self {
            turn,
            started: false,
            adopted_execution: None,
            assistant: None,
            tools: BTreeMap::new(),
            asked: BTreeSet::new(),
            usage: None,
            quiet_rebinds: 0,
            delivery: Delivery::default(),
        }
    }

    fn begin_rebind(&mut self) -> Result<(), RpcFault> {
        self.quiet_rebinds = self.quiet_rebinds.saturating_add(1);
        if self.quiet_rebinds > MAX_QUIET_REBINDS {
            return Err(RpcFault::internal(format!(
                "event stream ended {MAX_QUIET_REBINDS} times without progress"
            )));
        }
        Ok(())
    }

    async fn recover_after_rebind(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        events: &mut AdvisoryStream,
    ) -> Result<Option<Value>, RpcFault> {
        if self.started {
            self.delivery.gap();
            if let Some(result) = self.recover_owned(service, state, input, events).await? {
                return Ok(Some(result));
            }
        }
        if !service
            .client()
            .session_active(&state.id)
            .await
            .map_err(remote)?
        {
            self.delivery.gap();
            return self
                .settle_idle(service, state, input, events)
                .await
                .map(Some);
        }
        if self.started {
            // Nothing left to ask does not mean the run is still this
            // prompt's: a later user input may have taken it in the gap,
            // and this prompt must not wait for, stop or answer that turn.
            if let PromotionState::Superseded(next_user) =
                service.promotion_state(state, input).await?
            {
                self.witness_queued_superseded(state, next_user.as_deref(), events)
                    .await;
                return self
                    .settle_superseded(service, state, input)
                    .await
                    .map(Some);
            }
        } else {
            match service.promotion_state(state, input).await? {
                PromotionState::Queued => {}
                PromotionState::Active(notices) => {
                    if let Some(result) = self
                        .adopt_active(service, state, input, notices, events)
                        .await?
                    {
                        return Ok(Some(result));
                    }
                }
                PromotionState::Superseded(next_user) => {
                    // This prompt already finished during the gap while a newer
                    // prompt is now running; settle our turn without hijacking.
                    self.delivery.gap();
                    self.witness_queued_superseded(state, next_user.as_deref(), events)
                        .await;
                    return self
                        .settle_superseded(service, state, input)
                        .await
                        .map(Some);
                }
            }
        }
        Ok(None)
    }

    async fn project(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        event: &crate::AdvisoryEvent,
        events: &mut AdvisoryStream,
    ) -> Result<Option<Value>, RpcFault> {
        match event.kind() {
            "session.step.started" => {
                self.assistant = event
                    .data()
                    .get("assistantMessageID")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            // Also after a gap: the service ends the stream when it discards
            // an attempt, and its retry restarts the block on the new stream.
            "session.text.started" | "session.reasoning.started" => {
                service
                    .slice_started(state, event, &mut self.delivery)
                    .await?
            }
            "session.text.delta" | "session.reasoning.delta" => {
                if !self.delivery.had_gap() {
                    let kind = if event.kind() == "session.text.delta" {
                        "agent_message_chunk"
                    } else {
                        "agent_thought_chunk"
                    };
                    let key = Delivery::live_key(event.data(), kind)?;
                    self.delivery
                        .send_text(
                            key,
                            field(event.data(), "delta")?,
                            service.chunk(state, event.data(), kind),
                        )
                        .await?;
                }
            }
            "session.tool.input.started" => {
                service
                    .tool_started(state, event.data(), &mut self.tools, &mut self.delivery)
                    .await?
            }
            "session.tool.called" => {
                service
                    .tool_called(state, event.data(), &mut self.tools, &mut self.delivery)
                    .await?
            }
            "session.tool.progress" => {}
            "session.tool.success" => {
                service
                    .tool_succeeded(state, event.data(), &mut self.tools, &mut self.delivery)
                    .await?
            }
            "session.tool.failed" => {
                service
                    .tool_failed(state, event.data(), &mut self.tools, &mut self.delivery)
                    .await?
            }
            "session.usage.updated" => self.usage = usage_value(event.data()),
            // A later user input may own the run from here (see `joined`).
            "session.input.promoted" => {
                return self.joined(service, state, input, event.data()).await
            }
            "session.execution.succeeded"
            | "session.execution.interrupted"
            | "session.execution.failed"
                if self.adopted_execution.is_some() =>
            {
                return self
                    .adopted_terminal(service, state, input, event, events)
                    .await;
            }
            "session.execution.succeeded" => {
                service.backfill(state, input, &mut self.delivery).await?;
                return service
                    .terminal_response(
                        state,
                        self.assistant.as_deref(),
                        self.usage.take(),
                        "end_turn",
                    )
                    .await
                    .map(Some);
            }
            "session.execution.interrupted" => {
                service.backfill(state, input, &mut self.delivery).await?;
                return Ok(Some(json!({"stopReason": "cancelled", "_meta": {}})));
            }
            "session.execution.failed" => {
                return self.failed(service, state, input, event.data()).await
            }
            _ => {}
        }
        Ok(None)
    }
}

impl AcpService {
    pub(super) async fn prompt(
        &self,
        params: Value,
        state: AttachedSession,
        intent: PromptIntent,
    ) -> Result<Value, RpcFault> {
        let content =
            content::prompt_content(&params, self.client().limits().values().stdin_bytes)?;
        let Some(turn) = intent.begin().await else {
            return Ok(json!({"stopReason": "cancelled", "_meta": {}}));
        };
        // Built-in names retain their meaning regardless of project catalogs.
        if is_compact(&content.text) {
            return self.compact(&state, &content.text, &turn).await;
        }
        // Nothing is sent unless a lost window made the service forget them.
        if !self.register_mcp_for(&state, &turn).await? {
            return Ok(cancelled());
        }
        // The prompt's own stream holds the Session's window while it runs,
        // so it needs no stream beyond the one the idle window frees.
        let Some(mut lending) = self.windows.lend(&state.id).await? else {
            return Ok(cancelled());
        };
        // Cover every await, including delayed handshakes, permission callbacks
        // and gap recovery. Dropping the future closes its stream immediately.
        let settlement = turn.settlement();
        tokio::select! {
            biased;
            // A detach ends the turn, not its input: another window can keep
            // that input runnable, so only an answered stop (or a prompt that
            // never left) lets the turn be called cancelled.
            () = lending.wait_revoked() => if settlement.withdrawn() {
                Ok(cancelled())
            } else {
                Err(RpcFault::internal(
                    "the Session was detached before a stop of this prompt's input was \
                     confirmed: it may still run",
                ))
            },
            result = self.borrowed_prompt(state, content, turn, &mut lending) => result,
        }
    }

    async fn borrowed_prompt(
        &self,
        state: AttachedSession,
        content: content::PromptContent,
        mut turn: Turn,
        lending: &mut Lending,
    ) -> Result<Value, RpcFault> {
        let minted = self.mint_input()?;
        let Some(events) = self.subscribe(&state, &minted, lending).await? else {
            return Ok(cancelled());
        };
        let mut body = json!({"text": content.text, "delivery": "steer"});
        if !content.files.is_empty() {
            body["files"] = Value::Array(content.files);
        }
        let Some(admitted) = self.admit_prompt(&state, &mut turn, minted, body).await? else {
            return Ok(cancelled());
        };
        let input = admitted
            .get("data")
            .and_then(|value| value.get("id"))
            .and_then(Value::as_str)
            .ok_or_else(|| RpcFault::internal("prompt admission response is malformed"))?;
        // Admitted but blocked before its turn began: it stays queued and no
        // execution follows, so the turn ends here with the reason.
        if let Some(reason) = admitted.pointer("/queued/reason").and_then(Value::as_str) {
            let text = queued_text(reason);
            self.update(&state, notice_update(input, &text)).await?;
            return Ok(json!({"stopReason": "end_turn", "_meta": {}}));
        }
        self.stream_prompt(&state, input, events, turn, lending)
            .await
    }

    /// Subscribe as `state`'s approver for `input`: its permission requests
    /// reach this client as `session/request_permission` once `input` owns the
    /// turn, without holding an earlier turn's approval open while queued.
    /// The stream also holds `state`'s window, which the prompt borrows.
    async fn subscribe(
        &self,
        state: &AttachedSession,
        input: &str,
        lending: &mut Lending,
    ) -> Result<Option<AdvisoryStream>, RpcFault> {
        use std::time::Duration;
        use tokio::time::{sleep, timeout};

        if lending.is_revoked() {
            return Ok(None);
        }
        let open = || self.client().prompt_events(&state.id, input);
        let mut events = match open().await {
            Ok(stream) => stream,
            Err(error) if capacity(&error) => {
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

    async fn stream_prompt(
        &self,
        state: &AttachedSession,
        input: &str,
        mut events: AdvisoryStream,
        turn: Turn,
        lending: &mut Lending,
    ) -> Result<Value, RpcFault> {
        let mut prompt = PromptEvents::new(turn);
        loop {
            let next = tokio::select! {
                biased;
                // Checked first: a busy stream from another client's run
                // must not keep this queued turn from learning its stop.
                outcome = prompt.turn.stopped(), if !prompt.started => Err(outcome),
                next = events.next() => Ok(next),
            };
            let next = match next {
                Ok(next) => next,
                // A stop of this turn's input settled before its turn began.
                // Durable truth says what it achieved; a promoted input's run
                // is followed to its own terminal through a rebind.
                Err(outcome) => match self.cancel_before_start(state, input, outcome).await? {
                    Some(result) => return Ok(result),
                    None => Err(ApiClientError::EventClosed),
                },
            };
            let event = match next {
                Ok(event) => event,
                // A publication refusal, overflow or transport loss can end
                // this advisory stream; normal execution terminals leave it
                // open. Rebind first, then recover any missing durable text.
                Err(
                    ApiClientError::EventClosed
                    | ApiClientError::Transport(_)
                    | ApiClientError::Local(_)
                    | ApiClientError::EventPendingBound { .. },
                ) => {
                    // Cancelled before its input began: the stream's loss says
                    // nothing of the stop, so wait for the stop to settle and
                    // read durable truth before calling the turn cancelled.
                    if !prompt.started && prompt.turn.is_cancelled() {
                        let outcome = prompt.turn.stop_settled(admission::STOP_SETTLE_WAIT).await;
                        if let Some(result) =
                            self.cancel_before_start(state, input, outcome).await?
                        {
                            return Ok(result);
                        }
                    }
                    lending.mark_disconnected();
                    self.registered_mcp.forget(&state.id).await;
                    drop(events);
                    prompt.begin_rebind()?;
                    let Some(replacement) = self.subscribe(state, input, lending).await? else {
                        return Ok(cancelled());
                    };
                    events = replacement;
                    if let Some(result) = prompt
                        .recover_after_rebind(self, state, input, &mut events)
                        .await?
                    {
                        return Ok(result);
                    }
                    continue;
                }
                Err(error) => return Err(remote(error)),
            };
            if event.session_id() != Some(&state.id) {
                continue;
            }
            prompt.quiet_rebinds = 0;
            match event.kind() {
                "session.input.promoted"
                    if event.data().get("inputID").and_then(Value::as_str) == Some(input) =>
                {
                    if !prompt.started {
                        self.mcp_notices(state, input).await?;
                    }
                    prompt.started = true;
                    prompt.adopted_execution = None;
                    continue;
                }
                // A queued prompt waits for its own promotion before reacting
                // to permissions, forms, or retry status from an earlier turn.
                _ if !prompt.started => continue,
                "permission.asked" => {
                    let asked = prompt.asked_live(self, state, input, event.data(), &mut events);
                    if let Some(result) = asked.await? {
                        return Ok(result);
                    }
                    continue;
                }
                "form.created" => {
                    self.cancel_form(state, event.data()).await;
                    continue;
                }
                "session.status" => {
                    if retry::is_attempt_retry(event.data()) {
                        prompt.delivery.witness_retry();
                    }
                    continue;
                }
                _ => {
                    if let Some(result) = prompt
                        .project(self, state, input, &event, &mut events)
                        .await?
                    {
                        return Ok(result);
                    }
                }
            }
        }
    }

    /// Classify `input` across bounded newest-first history pages after a gap.
    async fn promotion_state(
        &self,
        state: &AttachedSession,
        input: &str,
    ) -> Result<PromotionState, RpcFault> {
        let mut seen_later_user = None;
        let mut notices = Vec::new();
        let mut response = self
            .client()
            .get_value(&newest_history(state)?)
            .await
            .map_err(remote)?;
        for _page in 0..MAX_SETTLE_PAGES {
            let page = response
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcFault::internal("message history response is malformed"))?;
            if let Some(outcome) =
                classify_promotion_page(page, input, &mut seen_later_user, &mut notices)
            {
                return Ok(outcome);
            }
            let next = response
                .pointer("/cursor/next")
                .and_then(Value::as_str)
                .filter(|_| !page.is_empty())
                .map(str::to_owned);
            let Some(cursor) = next else {
                break;
            };
            response = self
                .client()
                .get_value(
                    &route::history(&state.id)
                        .map_err(remote)?
                        .with_query("cursor", &cursor),
                )
                .await
                .map_err(remote)?;
        }
        Ok(PromotionState::Queued)
    }

    /// The MCP notice this prompt's turn recorded before it planned, shown
    /// ahead of its answer. Best effort: an unreadable page costs the user
    /// the notice, never the prompt; the notice stays in history.
    async fn mcp_notices(&self, state: &AttachedSession, input: &str) -> Result<(), RpcFault> {
        let Ok(response) = self.client().get_value(&newest_history(state)?).await else {
            return Ok(());
        };
        let Some(messages) = response.get("data").and_then(Value::as_array) else {
            return Ok(());
        };
        let notices: Vec<(&str, &str)> = messages
            .iter()
            .take_while(|message| message.get("id").and_then(Value::as_str) != Some(input))
            .filter_map(|message| Some((message.get("id")?.as_str()?, mcp_notice(message)?)))
            .collect();
        for (id, text) in notices.into_iter().rev() {
            self.update(state, notice_update(id, text)).await?;
        }
        Ok(())
    }

    /// A text or reasoning block that starts again under a key already
    /// delivered belongs to a retried attempt, which writes it afresh. The
    /// client is told the answer restarts, and only the retry's text is owed.
    async fn slice_started(
        &self,
        state: &AttachedSession,
        event: &crate::AdvisoryEvent,
        delivery: &mut Delivery,
    ) -> Result<(), RpcFault> {
        let kind = if event.kind() == "session.text.started" {
            "agent_message_chunk"
        } else {
            "agent_thought_chunk"
        };
        let key = Delivery::live_key(event.data(), kind)?;
        if !delivery.restart_text(&key) {
            return Ok(());
        }
        self.restarted(state, kind, &key.0).await
    }

    /// Tell the client that `message`'s `kind` text restarts here.
    pub(super) async fn restarted(
        &self,
        state: &AttachedSession,
        kind: &str,
        message: &str,
    ) -> Result<(), RpcFault> {
        self.update(
            state,
            json!({
                "sessionUpdate": kind,
                "messageId": message,
                "content": {"type": "text", "text": RESTARTED_NOTICE},
            }),
        )
        .await
    }

    async fn chunk(
        &self,
        state: &AttachedSession,
        data: &BTreeMap<String, Value>,
        kind: &'static str,
    ) -> Result<(), RpcFault> {
        self.update(
            state,
            json!({
                "sessionUpdate": kind,
                "messageId": field(data, "assistantMessageID")?,
                "content": {"type": "text", "text": field(data, "delta")?},
            }),
        )
        .await
    }

    /// Admit a compaction request and end the turn at once: nothing runs now,
    /// so there is no stream to follow.
    async fn compact(
        &self,
        state: &AttachedSession,
        text: &str,
        turn: &Turn,
    ) -> Result<Value, RpcFault> {
        let instructions = text
            .trim()
            .strip_prefix("/compact")
            .unwrap_or_default()
            .trim();
        let mut body = json!({});
        if !instructions.is_empty() {
            body["instructions"] = json!(instructions);
        }
        let request = route::json(
            route::to(
                Operation::Session(SessionOperation::Compact),
                Some(&state.id),
            )
            .map_err(remote)?,
            &body,
        )
        .map_err(remote)?;
        let Some(admitted) = turn
            .submit(self.client().send_wire::<Value>(&request))
            .await
        else {
            return Ok(json!({"stopReason": "cancelled", "_meta": {}}));
        };
        admitted.map_err(remote)?;
        self.update(
            state,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": COMPACT_NOTICE},
            }),
        )
        .await?;
        Ok(json!({"stopReason": "end_turn", "_meta": {}}))
    }

    pub(super) async fn update(
        &self,
        state: &AttachedSession,
        update: Value,
    ) -> Result<(), RpcFault> {
        let update =
            super::tool_output::bounded(state.id.as_str(), update, self.peer()?.frame_limit())?;
        self.peer()?
            .notification(
                "session/update",
                json!({"sessionId": state.id.as_str(), "update": update}),
            )
            .await
            .map_err(|_| RpcFault::internal("session update delivery failed"))
    }
}

/// The pending permission `data` names, parsed before it is deduplicated or
/// shown to the editor, so a malformed id never reaches a prompt.
fn permission_id(data: &BTreeMap<String, Value>) -> Result<PermissionWireId, RpcFault> {
    route::permission(field(data, "id")?).map_err(|error| RpcFault::internal(error.to_string()))
}

fn field<'a>(data: &'a BTreeMap<String, Value>, key: &'static str) -> Result<&'a str, RpcFault> {
    data.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcFault::internal(format!("event {key} is malformed")))
}

pub(super) fn tool_kind(name: &str) -> &'static str {
    match name.to_ascii_lowercase().as_str() {
        "bash" | "shell" => "execute",
        "webfetch" => "fetch",
        "edit" | "apply_patch" | "patch" | "write" => "edit",
        "grep" | "glob" | "context" => "search",
        "read" => "read",
        "task" | "subagent" => "think",
        _ => "other",
    }
}

pub(super) fn tool_content(value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .map(|content| {
            content
                .iter()
                .filter_map(|item| match item.get("type").and_then(Value::as_str) {
                    Some("text") => Some(json!({"type":"content","content":{"type":"text","text":item.get("text")?}})),
                    Some("file") => Some(json!({"type":"content","content":{"type":"resource_link","uri":item.get("uri")?,"name":item.get("name").and_then(Value::as_str).unwrap_or("file"),"mimeType":item.get("mime")?}})),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, PartialEq, Eq)]
enum PromotionState {
    Queued,
    Active(Vec<(String, String)>),
    Superseded(Option<String>),
}

fn classify_promotion_page(
    page: &[Value],
    input: &str,
    seen_later_user: &mut Option<Option<String>>,
    notices: &mut Vec<(String, String)>,
) -> Option<PromotionState> {
    let oldest_user = |rows: &[Value]| {
        rows.iter().rev().find_map(|row| {
            (row.get("type").and_then(Value::as_str) == Some("user"))
                .then(|| row.get("id").and_then(Value::as_str).map(str::to_owned))
        })
    };
    let collect_notices = |rows: &[Value], out: &mut Vec<(String, String)>| {
        for row in rows {
            if let (Some(id), Some(text)) = (row.get("id").and_then(Value::as_str), mcp_notice(row))
            {
                out.push((id.to_owned(), text.to_owned()));
            }
        }
    };
    match settle_page(page, input) {
        SettlePage::Prompt(position) => {
            if let Some(next_user) =
                oldest_user(&page[..position]).or_else(|| seen_later_user.take())
            {
                return Some(PromotionState::Superseded(next_user));
            }
            collect_notices(&page[..position], notices);
            notices.reverse();
            Some(PromotionState::Active(std::mem::take(notices)))
        }
        SettlePage::Queued(_, _) => Some(PromotionState::Queued),
        SettlePage::Older => {
            if let Some(next_user) = oldest_user(page) {
                *seen_later_user = Some(next_user);
            } else if seen_later_user.is_none() {
                collect_notices(page, notices);
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{classify_promotion_page, PromotionState};
    use super::{
        failure_stop, finish_stop, mcp_notice, notice_update, queued_notice, queued_text,
        settle_page, SettlePage,
    };
    use serde_json::json;

    /// a settle walks page by page; another
    /// prompt's answer on a newer page is never borrowed, this prompt's own
    /// queued notice on an older page is found, another prompt's is not, and
    /// a prompt that ran later is found before its old notice.
    #[test]
    fn a_settle_walks_to_its_own_prompt_or_queued_notice() {
        let earlier = json!({"type":"assistant","id":"msg_earlier","text":"another answer"});
        assert_eq!(
            settle_page(std::slice::from_ref(&earlier), "msg_input"),
            SettlePage::Older
        );
        let notice = json!({"type":"system","id":"msg_q",
            "metadata":{"notRunYet":true,"messageID":"msg_input"},"text":"Not run yet: x."});
        assert_eq!(
            settle_page(std::slice::from_ref(&notice), "msg_input"),
            SettlePage::Queued("msg_q", "Not run yet: x.")
        );
        assert_eq!(
            settle_page(std::slice::from_ref(&notice), "msg_other"),
            SettlePage::Older
        );
        let promoted = [earlier, json!({"type":"user","id":"msg_input"}), notice];
        assert_eq!(settle_page(&promoted, "msg_input"), SettlePage::Prompt(1));
        assert!(queued_text("a reason").starts_with("Not run yet: a reason. "));
    }

    #[test]
    fn only_an_mcp_notice_row_is_shown_and_as_the_systems_words() {
        let notice = json!({"type":"system","id":"msg_a","metadata":{"mcpUnavailable":true},
            "text":"MCP servers are available again."});
        assert_eq!(
            mcp_notice(&notice),
            Some("MCP servers are available again.")
        );
        let queued = json!({"type":"system","id":"msg_q",
            "metadata":{"notRunYet":true,"messageID":"msg_input"},
            "text":"Not run yet: x. Your message is queued and runs on the next turn once this is fixed."});
        assert_eq!(
            mcp_notice(&queued),
            None,
            "a not-run-yet notice is not an MCP notice"
        );
        assert_eq!(
            queued_notice(&queued, "msg_input"),
            Some((
                "msg_q",
                "Not run yet: x. Your message is queued and runs on the next turn once this is fixed."
            ))
        );
        assert_eq!(
            queued_notice(&queued, "msg_other"),
            None,
            "another prompt's notice is not this prompt's"
        );
        let failure = json!({"type":"system","id":"msg_b","metadata":{"executionFailure":true},
            "text":"Execution failed: x"});
        assert_eq!(mcp_notice(&failure), None);
        let assistant = json!({"type":"assistant","metadata":{"mcpUnavailable":true},"text":"x"});
        assert_eq!(mcp_notice(&assistant), None);
        assert_eq!(
            notice_update("msg_a", "MCP servers are available again."),
            json!({"sessionUpdate":"agent_message_chunk","messageId":"msg_a",
                "content":{"type":"text","text":"[system] MCP servers are available again."}})
        );
    }

    #[test]
    fn terminal_reasons_cover_every_advertised_acp_outcome() {
        assert_eq!(finish_stop(None, "end_turn"), "end_turn");
        assert_eq!(finish_stop(Some("stop"), "end_turn"), "end_turn");
        assert_eq!(
            finish_stop(Some("length"), "end_turn"),
            "max_tokens",
            "length finish lost the ACP max_tokens reason"
        );
        assert_eq!(finish_stop(Some("content-filter"), "end_turn"), "refusal");
        assert_eq!(failure_stop(Some("aborted")), Some("cancelled"));
        assert_eq!(
            failure_stop(Some("provider.content-filter")),
            Some("refusal")
        );
        assert_eq!(failure_stop(Some("provider.error")), None);
    }

    #[test]
    fn promotion_classification_handles_multipage_active_superseded_and_queued() {
        let notice =
            json!({"type":"system","id":"msg_n","metadata":{"mcpUnavailable":true},"text":"down"});
        let asst = json!({"type":"assistant","id":"msg_r","text":"ok"});
        let own = json!({"type":"user","id":"inp_1"});
        let later = json!({"type":"user","id":"inp_2"});
        let (mut seen, mut notes) = (None, Vec::new());
        assert_eq!(
            classify_promotion_page(std::slice::from_ref(&asst), "inp_1", &mut seen, &mut notes),
            None
        );
        assert_eq!(
            classify_promotion_page(
                &[notice.clone(), own.clone()],
                "inp_1",
                &mut seen,
                &mut notes
            ),
            Some(PromotionState::Active(vec![(
                "msg_n".into(),
                "down".into()
            )]))
        );
        let (mut seen, mut notes) = (None, Vec::new());
        assert_eq!(
            classify_promotion_page(&[later], "inp_1", &mut seen, &mut notes),
            None
        );
        assert_eq!(
            classify_promotion_page(&[asst, own], "inp_1", &mut seen, &mut notes),
            Some(PromotionState::Superseded(Some("inp_2".into())))
        );
        let queued = json!({"type":"system","id":"msg_q","metadata":{"notRunYet":true,"messageID":"inp_1"},"text":"q"});
        let (mut seen, mut notes) = (None, Vec::new());
        assert_eq!(
            classify_promotion_page(&[queued], "inp_1", &mut seen, &mut notes),
            Some(PromotionState::Queued)
        );
    }
}
