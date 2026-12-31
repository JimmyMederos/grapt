//! Tool lifecycle projection and edited-file synchronization for ACP sessions.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::{field, tool_content, tool_kind, ToolState};
use crate::acp::delivery::Delivery;
use crate::acp::session_state::AttachedSession;
use crate::acp::{AcpService, RpcFault};

impl AcpService {
    pub(super) async fn tool_started(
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
        let ready = self
            .ready(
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
        delivery.send_call(&call, ready.send()).await
    }

    pub(super) async fn tool_called(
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

    pub(super) async fn tool_succeeded(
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
        let ready = self.ready(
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
        delivery.send_terminal(&call, ready.send()).await
    }

    pub(super) async fn tool_failed(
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
        let ready = self
            .ready(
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
        delivery.send_terminal(&call, ready.send()).await
    }

    pub(in crate::acp) async fn sync_edited_files(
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
