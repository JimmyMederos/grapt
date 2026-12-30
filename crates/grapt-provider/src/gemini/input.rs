//! Project typed conversation items to native model/user contents and function responses.
use crate::wire::object;
use crate::{CodexInputItem as Item, InputImages, MessageRole};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn push(contents: &mut Vec<Value>, role: &str, part: Value) {
    if let Some(last) = contents.last_mut().filter(|last| last["role"] == role) {
        if let Some(parts) = last["parts"].as_array_mut() {
            parts.push(part);
        }
    } else {
        let parts = Value::Array(vec![part]);
        contents.push(object([("role", role.into()), ("parts", parts)]));
    }
}
fn model(contents: &mut Vec<Value>, boundary: &mut bool, part: Value) {
    if *boundary && contents.last().is_some_and(|last| last["role"] == "model") {
        contents.push(json!({"role":"model","parts":[]}));
    }
    *boundary = false;
    push(contents, "model", part);
}
fn images(contents: &mut Vec<Value>, images: &InputImages) {
    for image in images.items() {
        push(
            contents,
            "user",
            json!({"inlineData":{"mimeType":image.media().mime(),"data":image.encoded()}}),
        );
    }
}

pub(super) fn project(
    input: &[Item],
    selected_model: &str,
) -> Result<(Vec<Value>, Vec<Value>), &'static str> {
    let mut contents = Vec::new();
    let mut system = Vec::new();
    let mut names = BTreeMap::new();
    let native_calls = native_calls(input)?;
    let mut boundary = false;
    for item in input {
        match item {
            Item::AssistantResponseStart | Item::UserTurnStart => {
                boundary = true;
            }
            Item::EffortUpdate(_) | Item::CompactionTrigger | Item::CompatibleReasoning(_) => {
                return Err("Gemini does not accept this input control")
            }
            Item::ProviderReplay(replay) => {
                let part = replay
                    .gemini_part()
                    .ok_or("foreign provider replay on Gemini")?;
                // Calls are emitted at their typed ToolCall position, not the artifact position.
                if part.get("functionCall").is_none() {
                    model(&mut contents, &mut boundary, part.clone());
                }
            }
            Item::Message(message) => match message.role {
                MessageRole::System | MessageRole::RuntimeContext => {
                    if contents.is_empty() {
                        system.push(json!({"text":message.content}));
                    } else {
                        push(
                            &mut contents,
                            "user",
                            json!({"text":format!("[System instruction update]\n{}", message.content)}),
                        );
                    }
                }
                MessageRole::User => push(&mut contents, "user", json!({"text":message.content})),
                MessageRole::Assistant => model(
                    &mut contents,
                    &mut boundary,
                    json!({"text":message.content}),
                ),
            },
            Item::ImageUser {
                text,
                images: media,
            } => {
                push(&mut contents, "user", json!({"text":text.as_str()}));
                images(&mut contents, media);
            }
            Item::ToolCall {
                call,
                tool,
                arguments,
            }
            | Item::TextToolCall {
                call,
                tool,
                input: arguments,
            } => {
                let typed = if matches!(item, Item::TextToolCall { .. }) {
                    Some(json!({"input":arguments.as_str()}))
                } else {
                    arguments.object()
                };
                let replaced = typed.is_none();
                let args = typed.unwrap_or_else(|| arguments.object_value());
                let function = object([
                    ("id", call.as_str().into()),
                    ("name", super::wire_name(tool.as_str()).into()),
                    ("args", args),
                ]);
                let part = call_part(
                    native_calls.get(call.as_str()).copied(),
                    function,
                    replaced,
                    selected_model,
                )?;
                if names
                    .insert(call.as_str(), super::wire_name(tool.as_str()))
                    .is_some()
                {
                    return Err("duplicate Gemini tool call identity");
                }
                model(&mut contents, &mut boundary, part);
            }
            Item::ToolOutput { .. } | Item::ImageToolOutput { .. } => {
                project_result(item, &names, &mut contents)?;
            }
        }
    }
    Ok((contents, system))
}

fn native_calls(input: &[Item]) -> Result<BTreeMap<&str, &Value>, &'static str> {
    let mut native_calls = BTreeMap::new();
    for item in input {
        if let Item::ProviderReplay(replay) = item {
            if let Some(part) = replay.gemini_part() {
                if let Some(id) = part["functionCall"]["id"].as_str() {
                    if native_calls.insert(id, part).is_some() {
                        return Err("duplicate Gemini call replay");
                    }
                }
            }
        }
    }
    Ok(native_calls)
}

fn call_part(
    native: Option<&Value>,
    function: Value,
    replaced: bool,
    selected_model: &str,
) -> Result<Value, &'static str> {
    if let Some(native) = native {
        // The native part carries the provider's own arguments. When
        // the typed arguments had to be replaced, only the call's
        // identity can agree.
        let agrees = if replaced {
            native["functionCall"]["id"] == function["id"]
                && native["functionCall"]["name"] == function["name"]
        } else {
            native["functionCall"] == function
        };
        if !agrees {
            return Err("Gemini native and typed call disagree");
        }
        Ok(native.clone())
    } else {
        let mut part = object([("functionCall", function)]);
        // Google documents this sentinel for imported/cross-model tool history
        // whose original signature is unavailable; live signatures are retained.
        if super::generation(selected_model).is_some_and(|major| major >= 3) {
            part["thoughtSignature"] = json!("skip_thought_signature_validator");
        }
        Ok(part)
    }
}

fn project_result(
    item: &Item,
    names: &BTreeMap<&str, String>,
    contents: &mut Vec<Value>,
) -> Result<(), &'static str> {
    let (call, response, media, missing_call) = match item {
        Item::ToolOutput {
            call,
            output,
            is_error,
        } => {
            let response = if *is_error {
                json!({"error":output.as_str()})
            } else {
                json!({"output":output.as_str()})
            };
            (call, response, None, "Gemini result has no call")
        }
        Item::ImageToolOutput {
            call,
            output,
            images,
        } => (
            call,
            json!({"output":output.as_str()}),
            Some(images),
            "Gemini image result has no call",
        ),
        _ => return Err("Gemini expected a tool result"),
    };
    let name = names.get(call.as_str()).ok_or(missing_call)?;
    let result = object([
        ("id", call.as_str().into()),
        ("name", name.as_str().into()),
        ("response", response),
    ]);
    push(contents, "user", object([("functionResponse", result)]));
    if let Some(media) = media {
        images(contents, media);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsigned_calls_carry_the_sentinel_from_the_third_generation_on() {
        for (model, expected) in [
            ("gemini-2.5-pro", false),
            ("gemini-3-pro", true),
            ("gemini-5-pro", true),
            ("gemini-flash-latest", false),
        ] {
            let part = call_part(None, json!({"name":"read"}), false, model);
            assert_eq!(
                part.is_ok_and(|part| part.get("thoughtSignature").is_some()),
                expected,
                "{model}"
            );
        }
    }
}
