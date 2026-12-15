//! Permission prompt forwarding and form cancellation for ACP sessions.

use std::collections::{BTreeMap, BTreeSet};

use grapt_client::api::route;
use grapt_client::contract::{Operation, PermissionOperation};
use grapt_client::wire::{PermissionWireId, Spelled};
use http::StatusCode;
use serde_json::{json, Value};

use super::{permission_id, remote, tool_kind, ToolState, CANCELLED_PERMISSION_GRACE};
use crate::acp::session_state::AttachedSession;
use crate::acp::turns::Turn;
use crate::acp::{AcpService, RpcFault};
use crate::ApiClientError;

impl AcpService {
    /// Asks the client about pending permissions a dropped stream never
    /// delivered.
    pub(super) async fn pending_permissions(
        &self,
        state: &AttachedSession,
        tools: &BTreeMap<String, ToolState>,
        asked: &mut BTreeSet<PermissionWireId>,
        turn: &mut Turn,
    ) -> Result<(), RpcFault> {
        let response = self
            .client()
            .send_wire::<Value>(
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

    pub(super) async fn permission(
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

    pub(super) async fn cancel_form(
        &self,
        state: &AttachedSession,
        data: &BTreeMap<String, Value>,
    ) {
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
}
