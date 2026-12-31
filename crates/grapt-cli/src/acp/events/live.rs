//! What a followed turn's events show its client, whoever opened the turn.
use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::{field, retry, usage_value, ToolState};
use crate::acp::delivery::Delivery;
use crate::acp::session_state::AttachedSession;
use crate::acp::{AcpService, RpcFault};

/// One turn as its client has been shown it.
#[derive(Debug, Default)]
pub(super) struct Live {
    pub(super) assistant: Option<String>,
    pub(super) tools: BTreeMap<String, ToolState>,
    pub(super) usage: Option<Value>,
    pub(super) delivery: Delivery,
}

impl Live {
    /// Show what `event` adds to the turn. Its terminals, inputs, approvals
    /// and forms are the caller's.
    pub(super) async fn show(
        &mut self,
        service: &AcpService,
        state: &AttachedSession,
        event: &crate::AdvisoryEvent,
    ) -> Result<(), RpcFault> {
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
            "session.status" if retry::is_attempt_retry(event.data()) => {
                self.delivery.witness_retry();
            }
            _ => {}
        }
        Ok(())
    }
}

impl AcpService {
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
}
