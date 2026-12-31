//! Permission prompt forwarding and form cancellation for ACP sessions.

use std::collections::BTreeMap;

use grapt_client::api::route;
use grapt_client::contract::{Operation, PermissionOperation};
use grapt_client::wire::{PermissionWireId, Spelled};
use grapt_types::SessionId;
use http::StatusCode;
use serde_json::{json, Value};

use super::{
    permission_id, remote, tool_kind, PromotionState, PromptEvents, ToolState,
    CANCELLED_PERMISSION_GRACE,
};
use crate::acp::client_slot::ClientSlot;
use crate::acp::peer::Peer;
use crate::acp::session_state::AttachedSession;
use crate::acp::turns::Turn;
use crate::acp::{AcpService, RpcFault};
use crate::client::AdvisoryStream;

impl PromptEvents {
    /// A started prompt's own pending approvals, after a gap, asked of the
    /// client; or the prompt's outcome when a later user input has taken its
    /// run, whose approvals are that input's prompt's to ask.
    ///
    /// The pending list is read before history. A later input's turn asks
    /// only once its promotion has committed, so an approval pending before
    /// a history read that shows no later user input is this prompt's own.
    pub(super) async fn recover_owned(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        events: &mut AdvisoryStream,
    ) -> Result<Option<Value>, RpcFault> {
        let pending: Vec<_> = service
            .pending_requests(state)
            .await?
            .into_iter()
            .filter(|(id, _)| !self.asked.contains(id))
            .collect();
        if pending.is_empty() {
            return Ok(None);
        }
        if let PromotionState::Superseded(next_user) = service.promotion_state(state, input).await?
        {
            self.witness_queued_superseded(state, next_user.as_deref(), events)
                .await;
            return self
                .settle_superseded(service, state, input)
                .await
                .map(Some);
        }
        for (id, data) in pending {
            self.asked.insert(id.clone());
            service
                .permission(state, &id, &data, &self.live.tools, &mut self.turn)
                .await?;
        }
        Ok(None)
    }

    /// An approval asked on the live stream, put to the client only if this
    /// prompt still owns the run, by the same rule as [`Self::recover_owned`]:
    /// one naming another input checks history so a later user input's ask
    /// settles this prompt instead of reaching the earlier client.
    pub(super) async fn asked_live(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        input: &str,
        data: &BTreeMap<String, Value>,
        events: &mut AdvisoryStream,
    ) -> Result<Option<Value>, RpcFault> {
        let request = permission_id(data)?;
        if self.asked.contains(&request) {
            return Ok(None);
        }
        if foreign_source(data, input) {
            if let PromotionState::Superseded(next_user) =
                service.promotion_state(state, input).await?
            {
                self.live.delivery.gap();
                self.witness_queued_superseded(state, next_user.as_deref(), events)
                    .await;
                return self
                    .settle_superseded(service, state, input)
                    .await
                    .map(Some);
            }
        }
        self.asked.insert(request.clone());
        service
            .permission(state, &request, data, &self.live.tools, &mut self.turn)
            .await?;
        Ok(None)
    }
}

fn foreign_source(data: &BTreeMap<String, Value>, input: &str) -> bool {
    data.get("source")
        .and_then(|value| value.get("messageID"))
        .and_then(Value::as_str)
        .is_some_and(|id| id != input)
}

impl AcpService {
    /// The Session's pending permission requests, by id.
    pub(super) async fn pending_requests(
        &self,
        state: &AttachedSession,
    ) -> Result<Vec<(PermissionWireId, BTreeMap<String, Value>)>, RpcFault> {
        let response = self
            .client()
            .get_value(
                &route::to(
                    Operation::Permission(PermissionOperation::SessionList),
                    Some(&state.id),
                )
                .map_err(remote)?,
            )
            .await
            .map_err(remote)?;
        let requests = response
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcFault::internal("permission list response is malformed"))?;
        let mut pending = Vec::new();
        for request in requests {
            if request.get("status").and_then(Value::as_str) != Some("pending") {
                continue;
            }
            let data = request
                .as_object()
                .map(|object| object.clone().into_iter().collect::<BTreeMap<_, _>>())
                .ok_or_else(|| RpcFault::internal("permission request is malformed"))?;
            pending.push((permission_id(&data)?, data));
        }
        Ok(pending)
    }

    pub(super) async fn permission(
        &self,
        state: &AttachedSession,
        request: &PermissionWireId,
        data: &BTreeMap<String, Value>,
        tools: &BTreeMap<String, ToolState>,
        turn: &mut Turn,
    ) -> Result<(), RpcFault> {
        let ask = Ask {
            peer: self.peer()?,
            client: self.client(),
            session: &state.id,
        };
        let tool = tools.get(asking_call(data, request));
        ask.put(request, data, tool, turn.cancelled()).await
    }

    /// Cancel a form its turn waits for. False when the service did not
    /// confirm it is settled, so its turn still waits.
    pub(super) async fn settle_form(
        &self,
        state: &AttachedSession,
        data: &BTreeMap<String, Value>,
    ) -> bool {
        let Some(form) = data.get("form") else {
            return true;
        };
        // One its turn does not wait for is another window's to answer.
        if form.pointer("/metadata/delivery").and_then(Value::as_str) == Some("async") {
            return true;
        }
        let Some(form) = form.get("id").and_then(Value::as_str) else {
            return true;
        };
        let request = route::form(form)
            .and_then(|form| route::form_cancel(&state.id, &form))
            .and_then(|request| route::json(request, &json!({})));
        match request {
            Ok(request) => match self.client().send_wire_empty(&request).await {
                Ok(()) => true,
                // Another window settled it first.
                Err(error) => error.refused_status() == Some(StatusCode::CONFLICT),
            },
            Err(_) => false,
        }
    }

    pub(super) async fn cancel_form(
        &self,
        state: &AttachedSession,
        data: &BTreeMap<String, Value>,
    ) {
        if !self.settle_form(state, data).await {
            let _interrupt = self.client().interrupt(&state.id).await;
        }
    }
}

/// The tool call a permission request is about, or the request itself.
pub(super) fn asking_call<'a>(
    data: &'a BTreeMap<String, Value>,
    request: &'a PermissionWireId,
) -> &'a str {
    data.get("source")
        .and_then(|value| value.get("callID"))
        .and_then(Value::as_str)
        .unwrap_or(request.spelled())
}

/// Where a permission request is put, and its answer sent.
pub(super) struct Ask<'a> {
    pub(super) peer: &'a Peer,
    pub(super) client: &'a ClientSlot,
    pub(super) session: &'a SessionId,
}

impl Ask<'_> {
    /// Put `request` to the client and reply as it decides. Once `cancelled`
    /// resolves, the client has [`CANCELLED_PERMISSION_GRACE`] left to answer.
    pub(super) async fn put(
        self,
        request: &PermissionWireId,
        data: &BTreeMap<String, Value>,
        tool: Option<&ToolState>,
        cancelled: impl std::future::Future<Output = ()>,
    ) -> Result<(), RpcFault> {
        let call = asking_call(data, request);
        let action = data.get("action").and_then(Value::as_str).unwrap_or("tool");
        let name = tool.map(|value| value.name.as_str()).unwrap_or(action);
        let result = self
            .peer
            .request_until(
                "session/request_permission",
                json!({
                    "sessionId": self.session.as_str(),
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
                    cancelled.await;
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
            route::permission_reply(self.session, request).map_err(remote)?,
            &json!({"reply": reply}),
        )
        .map_err(remote)?;
        match self.client.send_wire_empty(&request).await {
            Ok(()) => Ok(()),
            // Settled elsewhere first (a cancel's interrupt, another
            // approver): the reply has nothing left to decide.
            Err(error) if error.refused_status() == Some(StatusCode::CONFLICT) => Ok(()),
            Err(error) => Err(remote(error)),
        }
    }
}
