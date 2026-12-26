//! Native Gemini GenerateContent protocol; shared bounded transport and vault authority.
// Copyright 2023 Vercel, Inc. SPDX-License-Identifier: Apache-2.0
// Adapted from vercel/ai packages/google/src at
// 7772d0ca0f7abc2cb2a0ad61b0272a72655d780d; see licenses/vercel-ai/.
mod decoder;
mod input;

use crate::request::{GoogleGeminiRequest, ToolChoice};
use crate::wire::object;
pub(crate) use decoder::Decoder;
use serde_json::{json, Value};

pub(crate) fn body(request: &GoogleGeminiRequest) -> Result<Value, &'static str> {
    let thinking = request
        .model
        .variant()
        .map(|variant| thinking_level(request.model.model().as_str(), variant.as_str()))
        .transpose()?;
    let (mut contents, system) = input::project(&request.messages, request.model.model().as_str())?;
    let mut body = json!({});
    if !system.is_empty() {
        if request.model.model().as_str().starts_with("gemma-") {
            if let Some(parts) = contents
                .first_mut()
                .filter(|first| first["role"] == "user")
                .and_then(|first| first["parts"].as_array_mut())
            {
                parts.splice(..0, system);
            } else {
                let first = [("role", "user".into()), ("parts", Value::Array(system))];
                contents.insert(0, object(first));
            }
        } else {
            body["systemInstruction"] = object([("parts", Value::Array(system))]);
        }
    }
    body["contents"] = Value::Array(contents);
    if let Some(bound) = request.max_tokens {
        body["generationConfig"]["maxOutputTokens"] = json!(bound.value());
    }
    if let Some(level) = thinking {
        // A selected level also asks for the thought summaries the decoder
        // already keeps as reasoning.
        body["generationConfig"]["thinkingConfig"] =
            json!({"includeThoughts":true, "thinkingLevel":level});
    }
    if !request.tools.is_empty() {
        let mut names = std::collections::BTreeSet::new();
        if request
            .tools
            .iter()
            .any(|tool| !names.insert(wire_name(&tool.name)))
        {
            return Err("Gemini function aliases collide");
        }
        let declarations = request
            .tools
            .iter()
            .map(|tool| {
                if tool.input_format != crate::ToolInputFormat::Json {
                    return Err("Gemini tools require JSON input");
                }
                let schema: Value = serde_json::from_str(&tool.input_schema)
                    .map_err(|_| "Gemini tool schema is invalid")?;
                let mut declaration = object([
                    ("name", wire_name(&tool.name).into()),
                    ("parametersJsonSchema", schema),
                ]);
                if let Some(description) = &tool.description {
                    declaration["description"] = json!(description);
                }
                Ok(declaration)
            })
            .collect::<Result<Vec<_>, &'static str>>()?;
        let tools = object([("functionDeclarations", Value::Array(declarations))]);
        body["tools"] = Value::Array(vec![tools]);
        let mut config = json!({"mode": match request.tool_choice { Some(ToolChoice::None) => "NONE", Some(ToolChoice::Required | ToolChoice::Named {..}) => "ANY", _ => "AUTO" }});
        if let Some(ToolChoice::Named { tool }) = &request.tool_choice {
            config["allowedFunctionNames"] = json!([wire_name(tool)]);
        }
        body["toolConfig"] = object([("functionCallingConfig", config)]);
    }
    Ok(body)
}

/// The major version a Gemini model id names, such as 4 for `gemini-4-neon`.
fn generation(model: &str) -> Option<u32> {
    let version = model.strip_prefix("gemini-")?;
    let end = version
        .find(|next: char| !next.is_ascii_digit())
        .unwrap_or(version.len());
    version.get(..end)?.parse().ok()
}

/// Whether a Gemini model accepts a reasoning variant as its `thinkingLevel`.
pub fn gemini_accepts_thinking_level(model: &str, variant: &str) -> bool {
    thinking_level(model, variant).is_ok()
}

/// The `thinkingLevel` a selected reasoning variant sends. The catalog decides
/// which levels a model offers; this refuses only what Google documents as
/// rejected: `MINIMAL` on Gemini 4, and `XHIGH` on Gemini 3 and on Gemini 4
/// Carbon and Argon.
fn thinking_level(model: &str, variant: &str) -> Result<&'static str, &'static str> {
    let gemini_4 = model.starts_with("gemini-4");
    let no_xhigh = model.starts_with("gemini-3")
        || model.starts_with("gemini-4-carbon")
        || model.starts_with("gemini-4-argon");
    match variant {
        "minimal" if !gemini_4 => Ok("MINIMAL"),
        "low" => Ok("LOW"),
        "medium" => Ok("MEDIUM"),
        "high" => Ok("HIGH"),
        "xhigh" if !no_xhigh => Ok("XHIGH"),
        _ => Err("this Gemini model does not accept that thinking level; choose one it offers"),
    }
}

pub(crate) fn wire_name(name: &str) -> String {
    crate::wire::function_name(name, b"_-.:")
}
