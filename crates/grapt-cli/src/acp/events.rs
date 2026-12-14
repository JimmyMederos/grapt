//! Durable event projection, prompt terminals, permission callbacks, and replay.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use super::content;
use super::delivery::Delivery;
use super::prompt_rows::PromptRows;
use super::session_state::AttachedSession;
use super::turns::{PromptIntent, Turn};
use super::{AcpService, RpcFault};
use crate::client::AdvisoryStream;
use crate::ApiClientError;
use grapt_client::api::route;
use grapt_client::contract::Operation;
use grapt_client::transport::WireRequest;
use grapt_client::wire::{PermissionWireId, Spelled};
use http::StatusCode;

mod retry;
mod terminals;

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

struct PromptEvents {
    turn: Turn,
    started: bool,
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
            assistant: None,
            tools: BTreeMap::new(),
            asked: BTreeSet::new(),
            usage: None,
            quiet_rebinds: 0,
            delivery: Delivery::default(),
        }
    }

    async fn rebind(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        events: &mut AdvisoryStream,
    ) -> Result<Option<Value>, RpcFault> {
        self.quiet_rebinds = self.quiet_rebinds.saturating_add(1);
        if self.quiet_rebinds > MAX_QUIET_REBINDS {
            return Err(RpcFault::internal(format!(
                "event stream ended {MAX_QUIET_REBINDS} times without progress"
            )));
        }
        *events = service.subscribe(state).await?;
        self.delivery.gap();
        service
            .pending_permissions(state, &self.tools, &mut self.asked, &mut self.turn)
            .await?;
        if !service
            .client()
            .session_active(&state.id)
            .await
            .map_err(remote)?
        {
            self.witness_queued(state, events).await;
            return service
                .settled_response(state, input, self.usage.take(), &mut self.delivery)
                .await
                .map(Some);
        }
        // The promotion may have been in the dropped frames; the
        // Session is still running this prompt.
        self.started = true;
        Ok(None)
    }

    async fn project(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        event: &crate::AdvisoryEvent,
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

    async fn failed(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        data: &BTreeMap<String, Value>,
    ) -> Result<Option<Value>, RpcFault> {
        service.backfill(state, input, &mut self.delivery).await?;
        let error_type = data
            .get("error")
            .and_then(|value| value.get("type"))
            .and_then(Value::as_str);
        if let Some(stop) = failure_stop(error_type) {
            if stop == "cancelled" {
                return Ok(Some(json!({"stopReason": stop, "_meta": {}})));
            }
            return service
                .terminal_response(state, self.assistant.as_deref(), self.usage.take(), stop)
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
        let mut events = self.subscribe(&state).await?;
        let mut body = json!({"text": content.text, "delivery": "steer"});
        if !content.files.is_empty() {
            body["files"] = Value::Array(content.files);
        }
        let request = route::json(
            route::to(Operation::SessionPrompt, Some(&state.id)).map_err(remote)?,
            &body,
        )
        .map_err(remote)?;
        let Some(admitted) = turn
            .submit(self.client().send_wire::<Value>(&request))
            .await
        else {
            return Ok(json!({"stopReason": "cancelled", "_meta": {}}));
        };
        let admitted = admitted.map_err(remote)?;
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
        self.stream_prompt(&state, input, &mut events, turn).await
    }

    /// Subscribe as `state`'s approver: its permission requests reach this
    /// client as `session/request_permission` instead of failing unattended.
    async fn subscribe(&self, state: &AttachedSession) -> Result<AdvisoryStream, RpcFault> {
        let mut events = self
            .client()
            .events_with_approver(Some(&state.id))
            .await
            .map_err(remote)?;
        let connected = events.next().await.map_err(remote)?;
        if connected.kind() != "server.connected" {
            return Err(RpcFault::internal("event stream did not establish"));
        }
        Ok(events)
    }

    async fn stream_prompt(
        &self,
        state: &AttachedSession,
        input: &str,
        events: &mut AdvisoryStream,
        turn: Turn,
    ) -> Result<Value, RpcFault> {
        let mut prompt = PromptEvents::new(turn);
        loop {
            let event = match events.next().await {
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
                    if let Some(result) = prompt.rebind(self, state, input, events).await? {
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
                "permission.asked" => {
                    let request = permission_id(event.data())?;
                    if prompt.asked.insert(request.clone()) {
                        self.permission(
                            state,
                            &request,
                            event.data(),
                            &prompt.tools,
                            &mut prompt.turn,
                        )
                        .await?;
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
                "session.input.promoted"
                    if event.data().get("inputID").and_then(Value::as_str) == Some(input) =>
                {
                    if !prompt.started {
                        self.mcp_notices(state, input).await?;
                    }
                    prompt.started = true;
                    continue;
                }
                _ if !prompt.started => continue,
                _ => {
                    if let Some(result) = prompt.project(self, state, input, &event).await? {
                        return Ok(result);
                    }
                }
            }
        }
    }

    async fn tool_started(
        &self,
        state: &AttachedSession,
        data: &BTreeMap<String, Value>,
        tools: &mut BTreeMap<String, ToolState>,
        delivery: &mut Delivery,
    ) -> Result<(), RpcFault> {
        let call = field(data, "callID")?.to_owned();
        let name = field(data, "name")?.to_owned();
        tools.insert(
            call.clone(),
            ToolState {
                name: name.clone(),
                input: json!({}),
            },
        );
        if delivery.had_gap() || delivery.terminal_sent(&call) {
            return Ok(());
        }
        self.update(
            state,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call.clone(),
                "title": name,
                "kind": tool_kind(&name),
                "status": "pending",
                "rawInput": {},
            }),
        )
        .await?;
        delivery.record_call(&call)?;
        Ok(())
    }

    async fn tool_called(
        &self,
        state: &AttachedSession,
        data: &BTreeMap<String, Value>,
        tools: &mut BTreeMap<String, ToolState>,
        delivery: &mut Delivery,
    ) -> Result<(), RpcFault> {
        let call = field(data, "callID")?.to_owned();
        let input = data.get("input").cloned().unwrap_or_else(|| json!({}));
        let tool = tools.entry(call.clone()).or_insert_with(|| ToolState {
            name: "tool".to_owned(),
            input: json!({}),
        });
        tool.input = input.clone();
        let name = tool.name.clone();
        if delivery.had_gap() || delivery.terminal_sent(&call) {
            return Ok(());
        }
        self.update(
            state,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call,
                "title": name,
                "kind": tool_kind(&name),
                "status": "in_progress",
                "rawInput": input,
            }),
        )
        .await?;
        Ok(())
    }

    async fn tool_succeeded(
        &self,
        state: &AttachedSession,
        data: &BTreeMap<String, Value>,
        tools: &mut BTreeMap<String, ToolState>,
        delivery: &mut Delivery,
    ) -> Result<(), RpcFault> {
        let call = field(data, "callID")?.to_owned();
        let tool = tools.remove(&call).unwrap_or_default();

        if delivery.had_gap() || delivery.terminal_sent(&call) {
            return Ok(());
        }
        if delivery.claim_sync(&call)? {
            self.sync_edited_files(state, data).await?;
        }
        self.update(
            state,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call.clone(),
                "title": tool.name,
                "kind": tool_kind(&tool.name),
                "status": "completed",
                "content": tool_content(data.get("content")),
                "rawInput": tool.input,
                "rawOutput": {"metadata": data.get("metadata").cloned().unwrap_or_else(|| json!({}))},
            }),
        )
        .await?;
        delivery.record_terminal(&call)?;
        Ok(())
    }

    async fn tool_failed(
        &self,
        state: &AttachedSession,
        data: &BTreeMap<String, Value>,
        tools: &mut BTreeMap<String, ToolState>,
        delivery: &mut Delivery,
    ) -> Result<(), RpcFault> {
        let call = field(data, "callID")?.to_owned();
        let tool = tools.remove(&call).unwrap_or_default();
        let message = data
            .get("error")
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Tool failed");
        if delivery.had_gap() || delivery.terminal_sent(&call) {
            return Ok(());
        }
        self.update(
            state,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": call.clone(),
                "title": tool.name,
                "kind": tool_kind(&tool.name),
                "status": "failed",
                "content": [{"type":"content","content":{"type":"text","text":message}}],
                "rawInput": tool.input,
                "rawOutput": {"error": message},
            }),
        )
        .await?;
        delivery.record_terminal(&call)?;
        Ok(())
    }

    /// Asks the client about pending permissions a dropped stream never
    /// delivered.
    async fn pending_permissions(
        &self,
        state: &AttachedSession,
        tools: &BTreeMap<String, ToolState>,
        asked: &mut BTreeSet<PermissionWireId>,
        turn: &mut Turn,
    ) -> Result<(), RpcFault> {
        let response = self
            .client()
            .send_wire::<Value>(
                &route::to(Operation::SessionPermissionList, Some(&state.id)).map_err(remote)?,
            )
            .await
            .map_err(remote)?;
        let requests = response
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcFault::internal("permission list response is malformed"))?;
        for request in requests {
            if request.get("status").and_then(Value::as_str) != Some("pending") {
                continue;
            }
            let data = request
                .as_object()
                .map(|object| object.clone().into_iter().collect::<BTreeMap<_, _>>())
                .ok_or_else(|| RpcFault::internal("permission request is malformed"))?;
            let id = permission_id(&data)?;
            if asked.insert(id.clone()) {
                self.permission(state, &id, &data, tools, turn).await?;
            }
        }
        Ok(())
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
            route::to(Operation::SessionCompact, Some(&state.id)).map_err(remote)?,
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

    async fn permission(
        &self,
        state: &AttachedSession,
        request: &PermissionWireId,
        data: &BTreeMap<String, Value>,
        tools: &BTreeMap<String, ToolState>,
        turn: &mut Turn,
    ) -> Result<(), RpcFault> {
        let call = data
            .get("source")
            .and_then(|value| value.get("callID"))
            .and_then(Value::as_str)
            .unwrap_or(request.spelled());
        let action = data.get("action").and_then(Value::as_str).unwrap_or("tool");
        let tool = tools.get(call);
        let name = tool.map(|value| value.name.as_str()).unwrap_or(action);
        let result = self
            .peer()?
            .request_until(
                "session/request_permission",
                json!({
                    "sessionId": state.id.as_str(),
                    "toolCall": {
                        "toolCallId": call,
                        "title": name,
                        "kind": tool_kind(name),
                        "status": "pending",
                        "rawInput": tool.map(|value| value.input.clone()).unwrap_or_else(|| data.get("metadata").cloned().unwrap_or_else(|| json!({}))),
                        "locations": data.get("resources").and_then(Value::as_array).map(|resources| resources.iter().filter_map(Value::as_str).filter(|value| *value != "*").map(|path| json!({"path":path})).collect::<Vec<_>>()).unwrap_or_default(),
                    },
                    "options": [
                        {"optionId":"once","kind":"allow_once","name":"Allow once"},
                        {"optionId":"always","kind":"allow_always","name":"Always allow"},
                        {"optionId":"reject","kind":"reject_once","name":"Reject"},
                    ],
                }),
                async {
                    turn.cancelled().await;
                    tokio::time::sleep(CANCELLED_PERMISSION_GRACE).await;
                },
            )
            .await;
        // A cancelled turn's interrupt settles its permissions. A client that
        // never answers the abandoned request cannot hold the turn open.
        let Some(result) = result else {
            return Ok(());
        };
        let reply = result
            .ok()
            .as_ref()
            .and_then(|value| value.get("outcome"))
            .filter(|value| value.get("outcome").and_then(Value::as_str) == Some("selected"))
            .and_then(|value| value.get("optionId"))
            .and_then(Value::as_str)
            .filter(|value| matches!(*value, "once" | "always"))
            .unwrap_or("reject")
            .to_owned();
        let request = route::json(
            route::permission_reply(&state.id, request).map_err(remote)?,
            &json!({"reply": reply}),
        )
        .map_err(remote)?;
        match self.client().send_wire_empty(&request).await {
            Ok(()) => Ok(()),
            // Settled elsewhere first (a cancel's interrupt, another
            // approver): the reply has nothing left to decide.
            Err(
                ApiClientError::Status(StatusCode::CONFLICT)
                | ApiClientError::LocalStatus {
                    status: StatusCode::CONFLICT,
                    ..
                }
                | ApiClientError::StatusDetail {
                    status: StatusCode::CONFLICT,
                    ..
                },
            ) => Ok(()),
            Err(error) => Err(remote(error)),
        }
    }

    async fn cancel_form(&self, state: &AttachedSession, data: &BTreeMap<String, Value>) {
        let form = data
            .get("form")
            .and_then(|value| value.get("id"))
            .and_then(Value::as_str);
        if let Some(form) = form {
            let result = match route::form(form)
                .and_then(|form| route::form_cancel(&state.id, &form))
                .and_then(|request| route::json(request, &json!({})))
            {
                Ok(request) => self.client().send_wire_empty(&request).await,
                Err(error) => Err(error),
            };
            if result.is_err() {
                let _interrupt = self.client().interrupt(&state.id).await;
            }
        }
    }

    pub(super) async fn sync_edited_files(
        &self,
        state: &AttachedSession,
        data: &BTreeMap<String, Value>,
    ) -> Result<(), RpcFault> {
        if !self.client_writes_files() {
            return Ok(());
        }
        let files = data
            .get("metadata")
            .and_then(|value| value.get("files"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for file in files {
            let Some(raw) = file.get("file").and_then(Value::as_str) else {
                continue;
            };
            let path = std::path::Path::new(raw);
            let target = if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::path::Path::new(&state.cwd).join(path)
            };
            let root = std::path::PathBuf::from(&state.cwd);
            let peer = self.peer()?;
            // The whole request must fit one outbound frame; a larger read
            // could never be sent.
            let maximum = self
                .client()
                .limits()
                .values()
                .stdin_bytes
                .min(peer.frame_limit());
            let read = tokio::task::spawn_blocking(move || {
                let root = std::fs::canonicalize(root).ok()?;
                let target = std::fs::canonicalize(target).ok()?;
                if !target.starts_with(&root) {
                    return None;
                }
                let metadata = std::fs::metadata(&target).ok()?;
                let size = usize::try_from(metadata.len()).ok()?;
                if size > maximum {
                    return None;
                }
                std::fs::read_to_string(&target)
                    .ok()
                    .map(|content| (target, content))
            })
            .await;
            let Ok(Some((target, content))) = read else {
                continue;
            };
            let Some(path) = target.to_str() else {
                continue;
            };
            let params = json!({"sessionId": state.id.as_str(), "path": path, "content": content});
            if !write_fits(&params, peer.frame_limit()) {
                // The edit is on disk; only the editor's buffer refresh is
                // skipped, and the operator learns why.
                peer.diagnostic(format!(
                    "ACP edited-file sync skipped {path}: its write request exceeds the {}-byte \
                     frame bound; reload the file in the editor to see the change",
                    peer.frame_limit()
                ));
                continue;
            }
            peer.request("fs/write_text_file", params)
                .await
                .map_err(|fault| {
                    RpcFault::internal(format!(
                        "edited file synchronization failed: {}",
                        fault.message
                    ))
                })?;
        }
        Ok(())
    }
}

/// Whether a `fs/write_text_file` request with the widest correlation id
/// fits one outbound frame, newline included.
fn write_fits(params: &Value, maximum: usize) -> bool {
    serde_json::to_vec(&json!({
        "jsonrpc": "2.0", "id": format!("grapt-{}", u64::MAX),
        "method": "fs/write_text_file", "params": params,
    }))
    .is_ok_and(|bytes| bytes.len() < maximum)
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

fn usage_value(data: &BTreeMap<String, Value>) -> Option<Value> {
    let tokens = data.get("tokens")?.as_object()?;
    let input = nonnegative(tokens, "input")?;
    let output = nonnegative(tokens, "output")?;
    let thought = nonnegative(tokens, "reasoning").unwrap_or(0);
    let cache = tokens.get("cache").and_then(Value::as_object);
    let read = cache
        .and_then(|value| nonnegative(value, "read"))
        .unwrap_or(0);
    let write = cache
        .and_then(|value| nonnegative(value, "write"))
        .unwrap_or(0);
    let mut value = Map::new();
    value.insert("inputTokens".to_owned(), json!(input));
    value.insert("outputTokens".to_owned(), json!(output));
    value.insert(
        "totalTokens".to_owned(),
        json!(input
            .saturating_add(output)
            .saturating_add(thought)
            .saturating_add(read)
            .saturating_add(write)),
    );
    if thought > 0 {
        value.insert("thoughtTokens".to_owned(), json!(thought));
    }
    if read > 0 {
        value.insert("cachedReadTokens".to_owned(), json!(read));
    }
    if write > 0 {
        value.insert("cachedWriteTokens".to_owned(), json!(write));
    }
    Some(Value::Object(value))
}

fn nonnegative(value: &Map<String, Value>, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

/// What one history page, newest-first, holds for a settling prompt.
#[derive(Debug, PartialEq)]
pub(super) enum SettlePage<'a> {
    /// The prompt itself, at this index: the rows before it are its own.
    Prompt(usize),
    /// The prompt is queued: its own not-run-yet notice's id and text.
    Queued(&'a str, &'a str),
    /// Neither: rows newer than the prompt, or another prompt's.
    Older,
}

pub(super) fn settle_page<'a>(page: &'a [Value], input: &str) -> SettlePage<'a> {
    if let Some(position) = page
        .iter()
        .position(|message| message.get("id").and_then(Value::as_str) == Some(input))
    {
        return SettlePage::Prompt(position);
    }
    // A prompt that ran later is newer than its notice, so meeting the
    // notice first means the prompt is still queued.
    page.iter()
        .find_map(|message| queued_notice(message, input))
        .map_or(SettlePage::Older, |(id, text)| SettlePage::Queued(id, text))
}

/// History pages a settle reads back to its prompt, as `run` does.
pub(super) const MAX_SETTLE_PAGES: u16 = 200;

/// The text of a durable MCP notice row.
fn mcp_notice(message: &Value) -> Option<&str> {
    if message.get("type").and_then(Value::as_str) != Some("system")
        || message.pointer("/metadata/mcpUnavailable") != Some(&Value::Bool(true))
    {
        return None;
    }
    message.get("text").and_then(Value::as_str)
}

/// The id and text of the not-run-yet notice for `input`, a prompt that
/// stays queued because its turn was blocked: an exact messageID match only.
fn queued_notice<'a>(message: &'a Value, input: &str) -> Option<(&'a str, &'a str)> {
    if message.get("type").and_then(Value::as_str) != Some("system")
        || message.pointer("/metadata/notRunYet") != Some(&Value::Bool(true))
        || message
            .pointer("/metadata/messageID")
            .and_then(Value::as_str)
            != Some(input)
    {
        return None;
    }
    Some((message.get("id")?.as_str()?, message.get("text")?.as_str()?))
}

/// The not-run-yet words for a queued prompt's reason, as history shows them.
fn queued_text(reason: &str) -> String {
    format!("Not run yet: {reason}. Your message is queued and runs on the next turn once this is fixed.")
}

/// A notice as ACP shows product text: an agent chunk marked as the system's.
fn notice_update(id: &str, text: &str) -> Value {
    json!({
        "sessionUpdate": "agent_message_chunk",
        "messageId": id,
        "content": {"type": "text", "text": format!("[system] {text}")},
    })
}

/// The message of a durable execution failure row, as the live
/// `session.execution.failed` event carries it.
fn execution_failure(message: &Value) -> Option<&str> {
    if message.get("type").and_then(Value::as_str) != Some("system")
        || message.pointer("/metadata/executionFailure") != Some(&Value::Bool(true))
    {
        return None;
    }
    let text = message.get("text").and_then(Value::as_str)?;
    Some(text.strip_prefix("Execution failed: ").unwrap_or(text))
}

fn finish_stop(finish: Option<&str>, fallback: &'static str) -> &'static str {
    match finish {
        Some("length") => "max_tokens",
        Some("content-filter") => "refusal",
        _ => fallback,
    }
}

fn failure_stop(error_type: Option<&str>) -> Option<&'static str> {
    match error_type {
        Some("aborted") => Some("cancelled"),
        Some("provider.content-filter") => Some("refusal"),
        _ => None,
    }
}

/// The newest page of `state`'s durable history, newest first.
pub(super) fn newest_history(state: &AttachedSession) -> Result<WireRequest, RpcFault> {
    Ok(route::history(&state.id)
        .map_err(remote)?
        .with_query("order", "desc")
        .with_query("limit", "50"))
}

pub(super) fn remote(error: crate::ApiClientError) -> RpcFault {
    RpcFault::internal(format!("ordinary API request failed: {error}"))
}

#[cfg(test)]
mod tests {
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
}
