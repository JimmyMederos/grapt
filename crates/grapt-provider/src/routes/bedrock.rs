//! Native Converse request projection and event decoding.
//! License and attribution notices are retained in THIRD_PARTY_NOTICES.md.
use crate::wire::{message, object};
use crate::{BedrockConverseRequest, CodexInputItem, MessageRole, ToolChoice};
use serde_json::{json, Value};

pub(crate) fn body(request: &BedrockConverseRequest) -> Result<Value, &'static str> {
    let (messages, system) = project_messages(&request.messages)?;
    let mut body = json!({"inferenceConfig":{"maxTokens":request.max_tokens.value()}});
    body["messages"] = Value::Array(messages);
    if crate::replay::bedrock::binding_controls(request.model.model().as_str()) {
        body["additionalModelRequestFields"] = json!({
            "thinking":{"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"drop_block"}},
            "anthropic_beta":["thinking-binding-controls-2026-08-01"]
        });
    }
    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }
    add_tools(request, &mut body)?;
    Ok(body)
}

fn project_messages(input: &[CodexInputItem]) -> Result<(Vec<Value>, Vec<Value>), &'static str> {
    let mut messages: Vec<Value> = Vec::new();
    let mut system = Vec::new();
    for item in input {
        if let CodexInputItem::Message(message) = item {
            if message.role == MessageRole::System && messages.is_empty() {
                system.push(json!({"text":message.content}));
                continue;
            }
        }
        let Some((role, content)) = project_item(item)? else {
            continue;
        };
        if let Some(last) = messages.last_mut().filter(|last| last["role"] == role) {
            last["content"]
                .as_array_mut()
                .ok_or("invalid Bedrock message")?
                .extend(content);
        } else {
            messages.push(message(role, content));
        }
    }
    Ok((messages, system))
}

fn project_item(item: &CodexInputItem) -> Result<Option<(&'static str, Vec<Value>)>, &'static str> {
    let projected = match item {
        CodexInputItem::AssistantResponseStart | CodexInputItem::UserTurnStart => return Ok(None),
        CodexInputItem::Message(message) if message.role == MessageRole::System => (
            "user",
            vec![json!({"text":format!("[System instruction update]\n{}", message.content)})],
        ),
        CodexInputItem::Message(message) => (
            if message.role == MessageRole::Assistant {
                "assistant"
            } else {
                "user"
            },
            vec![json!({"text":message.content})],
        ),
        CodexInputItem::ToolCall {
            call,
            tool,
            arguments,
        } => {
            let call = object([
                ("toolUseId", call.as_str().into()),
                ("name", tool.as_str().into()),
                ("input", arguments.object_value()),
            ]);
            ("assistant", vec![object([("toolUse", call)])])
        }
        CodexInputItem::TextToolCall { call, tool, input } => (
            "assistant",
            vec![
                json!({"toolUse":{"toolUseId":call.as_str(),"name":tool.as_str(),"input":{"input":input.as_str()}}}),
            ],
        ),
        CodexInputItem::ToolOutput {
            call,
            output,
            is_error,
        } => (
            "user",
            vec![
                json!({"toolResult":{"toolUseId":call.as_str(),"content":[{"text":output.as_str()}],
                "status":if *is_error { "error" } else { "success" }}}),
            ],
        ),
        CodexInputItem::ImageUser { text, images } => {
            let content = (!text.as_str().trim().is_empty())
                .then(|| json!({"text":text.as_str()}))
                .into_iter()
                .chain(image_content(images))
                .collect();
            ("user", content)
        }
        CodexInputItem::ImageToolOutput {
            call,
            output,
            images,
        } => {
            let mut content = vec![json!({"text":output.as_str()})];
            content.extend(image_content(images));
            let result = object([
                ("toolUseId", call.as_str().into()),
                ("content", Value::Array(content)),
                ("status", "success".into()),
            ]);
            ("user", vec![object([("toolResult", result)])])
        }
        CodexInputItem::ProviderReplay(replay) => (
            "assistant",
            vec![replay
                .bedrock_block()
                .ok_or("Bedrock replay requires its original protocol")?],
        ),
        CodexInputItem::EffortUpdate(_) => return Err("Bedrock effort updates are not supported"),
        CodexInputItem::CompatibleReasoning(_) => {
            return Err("compatible reasoning requires its declared protocol")
        }
        CodexInputItem::CompactionTrigger => {
            return Err("Bedrock does not support Responses compaction")
        }
    };
    Ok(Some(projected))
}

fn add_tools(request: &BedrockConverseRequest, body: &mut Value) -> Result<(), &'static str> {
    if !request.tools.is_empty() {
        let tools = request
            .tools
            .iter()
            .map(|tool| {
                let mut hint = super::anthropic_tools::project(tool)?;
                let schema = object([("json", hint["input_schema"].take())]);
                let mut spec =
                    object([("name", tool.name.as_str().into()), ("inputSchema", schema)]);
                if let Some(description) = hint.get_mut("description") {
                    spec["description"] = description.take();
                }
                Ok(object([("toolSpec", spec)]))
            })
            .collect::<Result<Vec<_>, &'static str>>()?;
        body["toolConfig"] = object([("tools", Value::Array(tools))]);
        // Converse has no native "none". History still requires its tool
        // definitions; the summary owner refuses any returned tool effect.
        if request.tool_choice != Some(ToolChoice::None) {
            body["toolConfig"]["toolChoice"] = match &request.tool_choice {
                Some(ToolChoice::Required) => json!({"any":{}}),
                Some(ToolChoice::Named { tool }) => json!({"tool":{"name":tool}}),
                _ => json!({"auto":{}}),
            };
        }
    }
    Ok(())
}

fn image_content(images: &crate::InputImages) -> impl Iterator<Item = Value> + '_ {
    images.items().iter().map(|image| json!({"image":{
        "format":match image.media() { crate::ImageMedia::Png => "png", crate::ImageMedia::Jpeg => "jpeg", crate::ImageMedia::Gif => "gif", crate::ImageMedia::Webp => "webp" },
        "source":{"bytes":image.encoded()}
    }}))
}

use crate::decode_sink::DecodeSink;
use crate::{FinishReason, ProviderFailureClass, TokenUsage, ToolExecution};

/// messageStop precedes metadata; settle only after usage has arrived.
#[derive(Debug)]
pub(crate) struct BedrockDecoder {
    binding: crate::replay::ReplayBinding,
    started: bool,
    failed: bool,
    finish: Option<FinishReason>,
    usage: Option<TokenUsage>,
    metadata: bool,
    tools: std::collections::BTreeSet<String>,
    reasoning: Option<(String, crate::replay::bedrock::Accumulation)>,
}
impl BedrockDecoder {
    pub(crate) fn with_binding(binding: crate::replay::ReplayBinding) -> Self {
        Self {
            binding,
            started: false,
            failed: false,
            finish: None,
            usage: None,
            metadata: false,
            tools: Default::default(),
            reasoning: None,
        }
    }
    fn observe_usage(&mut self, value: &Value, sink: &mut DecodeSink<'_>) {
        self.usage = match crate::usage::normalize_bedrock_usage(value) {
            Ok(usage) => usage,
            Err(error) => {
                sink.invalid_usage(error);
                None
            }
        };
    }

    pub(crate) fn decode(&mut self, payload: &str, sink: &mut DecodeSink<'_>) {
        if self.failed {
            return;
        }
        if let Err(reason) = self.event(payload, sink) {
            self.failed = true;
            sink.fail(ProviderFailureClass::InvalidProviderOutput, reason);
        }
    }
    fn event(&mut self, payload: &str, sink: &mut DecodeSink<'_>) -> Result<(), &'static str> {
        let value: Value =
            serde_json::from_str(payload).map_err(|_| "invalid Bedrock event JSON")?;
        let event = value
            .as_object()
            .filter(|event| event.len() == 1)
            .ok_or("invalid Bedrock event envelope")?;
        let (kind, value) = event.iter().next().ok_or("empty Bedrock event")?;
        if self.finish.is_none() {
            sink.alive();
        }
        match kind.as_str() {
            "messageStart" => {
                if self.started || value["role"] != "assistant" {
                    return Err("invalid Bedrock message start");
                }
                self.started = true;
                sink.generation_started();
            }
            "contentBlockStart" => self.open_block(value, sink)?,
            "contentBlockDelta" => self.block_delta(value, sink)?,
            "contentBlockStop" => self.close_block(value, sink)?,
            "messageStop" => {
                self.require_started()?;
                if self.finish.is_some() || !self.tools.is_empty() || self.reasoning.is_some() {
                    return Err("invalid Bedrock message stop");
                }
                self.finish = Some(match value["stopReason"].as_str() {
                    Some("end_turn" | "stop_sequence") => FinishReason::Stop,
                    Some("tool_use") => FinishReason::ToolCalls,
                    Some("max_tokens" | "model_context_window_exceeded") => FinishReason::Length,
                    Some("content_filtered" | "guardrail_intervened") => {
                        FinishReason::ContentFilter
                    }
                    Some("malformed_model_output" | "malformed_tool_use") => {
                        return Err("Bedrock reported malformed model output")
                    }
                    _ => return Err("unknown Bedrock stop reason"),
                });
            }
            "metadata" => {
                if self.finish.is_none() || self.metadata {
                    return Err("Bedrock metadata is out of order");
                }
                self.observe_usage(value, sink);
                self.metadata = true;
                if let Some(finish) = self.finish {
                    sink.terminal(finish, self.usage.take());
                }
            }
            "exception" => self.exception(value, sink),
            _ => sink.unmodeled(),
        }
        Ok(())
    }
    fn open_block(&mut self, value: &Value, sink: &mut DecodeSink<'_>) -> Result<(), &'static str> {
        self.require_started()?;
        let index = index(value)?;
        if let Some(tool) = value["start"].get("toolUse") {
            if self.reasoning.is_some() || !self.tools.insert(index.clone()) {
                return Err("invalid Bedrock tool block");
            }
            let call = tool["toolUseId"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .and_then(grapt_types::ToolCallId::new)
                .ok_or("invalid Bedrock tool identity")?;
            let name = tool["name"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .ok_or("invalid Bedrock tool name")?;
            sink.tool_input_opened(&index, call, name, ToolExecution::Local);
        }
        Ok(())
    }

    fn block_delta(
        &mut self,
        value: &Value,
        sink: &mut DecodeSink<'_>,
    ) -> Result<(), &'static str> {
        self.require_started()?;
        let index = index(value)?;
        let delta = &value["delta"];
        if delta.as_object().is_none_or(|delta| delta.len() != 1) {
            return Err("Bedrock content delta must have one member");
        }
        if let Some(reasoning) = delta.get("reasoningContent") {
            if !self.tools.is_empty() {
                return Err("Bedrock reasoning overlaps tool input");
            }
            sink.close_text();
            let (held, accumulation) = self
                .reasoning
                .get_or_insert_with(|| (index.clone(), Default::default()));
            if *held != index {
                return Err("Bedrock reasoning blocks overlap");
            }
            sink.working();
            if let Some(text) = accumulation.delta(reasoning)? {
                sink.reasoning_delta(text);
            }
        } else if self.reasoning.is_some() {
            return Err("Bedrock content overlaps reasoning");
        } else if let Some(text) = delta["text"].as_str() {
            sink.text_delta(text);
        } else if let Some(input) = delta["toolUse"]["input"].as_str() {
            if !self.tools.contains(&index) {
                return Err("Bedrock tool delta has no opening");
            }
            sink.tool_input_delta(&index, input);
        } else {
            sink.unmodeled();
        }
        Ok(())
    }

    fn close_block(
        &mut self,
        value: &Value,
        sink: &mut DecodeSink<'_>,
    ) -> Result<(), &'static str> {
        self.require_started()?;
        let index = index(value)?;
        if let Some((held, _)) = &self.reasoning {
            if *held != index {
                return Err("Bedrock reasoning stop has another index");
            }
            let (_, accumulation) = self.reasoning.take().ok_or("missing Bedrock reasoning")?;
            let state = accumulation.finish(&self.binding)?;
            sink.reasoning_delta("");
            sink.close_reasoning_with_state(state);
        } else if self.tools.remove(&index) {
            sink.tool_input_final(&index, None);
            sink.tool_input_closed(&index);
        } else {
            sink.close_text();
            sink.close_reasoning();
        }
        Ok(())
    }

    fn exception(&mut self, value: &Value, sink: &mut DecodeSink<'_>) {
        self.failed = true;
        let (safe_kind, class) = match value["type"].as_str() {
            Some("throttlingException") => (
                "throttlingException",
                ProviderFailureClass::RateLimit { retry_after: None },
            ),
            Some("serviceUnavailableException") => (
                "serviceUnavailableException",
                ProviderFailureClass::ProviderInternal { retry_after: None },
            ),
            Some("internalServerException") => (
                "internalServerException",
                ProviderFailureClass::ProviderInternal { retry_after: None },
            ),
            Some("modelStreamErrorException") => (
                "modelStreamErrorException",
                ProviderFailureClass::ProviderInternal { retry_after: None },
            ),
            Some("validationException") => {
                ("validationException", ProviderFailureClass::InvalidRequest)
            }
            Some("accessDeniedException") => (
                "accessDeniedException",
                ProviderFailureClass::Authentication,
            ),
            _ => ("unknown", ProviderFailureClass::Transport),
        };
        let mut detail = format!("Bedrock returned a stream exception ({safe_kind})");
        if let Some(message) = value["message"]
            .as_str()
            .map(str::trim)
            .filter(|message| !message.is_empty())
        {
            detail.push_str(": ");
            detail.push_str(message);
        }
        let classification = (safe_kind == "validationException")
            .then(|| crate::classify::bedrock_context_classification(value))
            .flatten();
        sink.fail_classified(class, classification, &detail);
    }

    fn require_started(&self) -> Result<(), &'static str> {
        if self.started && self.finish.is_none() {
            Ok(())
        } else {
            Err("Bedrock event is out of order")
        }
    }
}
fn index(value: &Value) -> Result<String, &'static str> {
    value["contentBlockIndex"]
        .as_u64()
        .filter(|v| *v < 4096)
        .map(|v| v.to_string())
        .ok_or("invalid Bedrock content block index")
}
