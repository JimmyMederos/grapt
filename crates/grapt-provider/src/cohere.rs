//! Native Cohere V2 Chat on the shared bounded transport.
// Copyright 2023 Vercel, Inc. SPDX-License-Identifier: Apache-2.0
// Adapted from vercel/ai packages/cohere/src at
// 7772d0ca0f7abc2cb2a0ad61b0272a72655d780d; see licenses/vercel-ai/.
mod decoder;
mod input;
use crate::request::{CohereChatRequest, ToolChoice};
use crate::wire::object;
pub(crate) use decoder::Decoder;
use serde_json::{json, Value};

pub(crate) fn body(request: &CohereChatRequest) -> Result<Value, &'static str> {
    if request.model.variant().is_some() {
        return Err("Cohere generation variants are not configured");
    }
    let mut body = json!({
        "model":request.model.model().as_str(),
        "stream":true,
    });
    body["messages"] = Value::Array(input::project(&request.messages)?);
    if let Some(bound) = request.max_tokens {
        body["max_tokens"] = json!(bound.value());
    }
    let mut names = std::collections::BTreeSet::new();
    if request
        .tools
        .iter()
        .any(|tool| !names.insert(wire_name(&tool.name)))
    {
        return Err("Cohere function aliases collide");
    }
    let tools = request.tools.iter().filter(|tool| {
        !matches!(&request.tool_choice, Some(ToolChoice::Named {tool: selected}) if selected != &tool.name)
    }).map(|tool| {
        if tool.input_format != crate::ToolInputFormat::Json {
            return Err("Cohere tools require JSON input");
        }
        let schema: Value = serde_json::from_str(&tool.input_schema)
            .map_err(|_| "Cohere tool schema is invalid")?;
        let mut function = object([("name", wire_name(&tool.name).into()), ("parameters", schema)]);
        if let Some(description) = &tool.description {
            function["description"] = json!(description);
        }
        Ok(object([("type", "function".into()), ("function", function)]))
    }).collect::<Result<Vec<_>, &'static str>>()?;
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
        match request.tool_choice {
            Some(ToolChoice::None) => body["tool_choice"] = json!("NONE"),
            Some(ToolChoice::Required | ToolChoice::Named { .. }) => {
                body["tool_choice"] = json!("REQUIRED")
            }
            _ => (),
        }
    }
    Ok(body)
}

pub(crate) fn wire_name(name: &str) -> String {
    crate::wire::function_name(name, b"_")
}
