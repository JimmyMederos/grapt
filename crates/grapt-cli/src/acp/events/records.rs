//! Durable history record classification, usage projection, and stop reasons.

use std::collections::BTreeMap;

use grapt_client::api::route;
use grapt_client::transport::WireRequest;
use grapt_types::SessionId;
use serde_json::{json, Map, Value};

use crate::acp::session_state::AttachedSession;
use crate::acp::RpcFault;

pub(super) fn usage_value(data: &BTreeMap<String, Value>) -> Option<Value> {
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
pub(in crate::acp) enum SettlePage<'a> {
    /// The prompt itself, at this index: the rows before it are its own.
    Prompt(usize),
    /// The prompt is queued: its own not-run-yet notice's id and text.
    Queued(&'a str, &'a str),
    /// Neither: rows newer than the prompt, or another prompt's.
    Older,
}

pub(in crate::acp) fn settle_page<'a>(page: &'a [Value], input: &str) -> SettlePage<'a> {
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
pub(in crate::acp) const MAX_SETTLE_PAGES: u16 = 200;

/// The text of a durable MCP notice row.
pub(super) fn mcp_notice(message: &Value) -> Option<&str> {
    if message.get("type").and_then(Value::as_str) != Some("system")
        || message.pointer("/metadata/mcpUnavailable") != Some(&Value::Bool(true))
    {
        return None;
    }
    message.get("text").and_then(Value::as_str)
}

/// The id and text of the not-run-yet notice for `input`, a prompt that
/// stays queued because its turn was blocked: an exact messageID match only.
pub(super) fn queued_notice<'a>(message: &'a Value, input: &str) -> Option<(&'a str, &'a str)> {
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
pub(super) fn queued_text(reason: &str) -> String {
    format!("Not run yet: {reason}. Your message is queued and runs on the next turn once this is fixed.")
}

/// A notice as ACP shows product text: an agent chunk marked as the system's.
pub(super) fn notice_update(id: &str, text: &str) -> Value {
    json!({
        "sessionUpdate": "agent_message_chunk",
        "messageId": id,
        "content": {"type": "text", "text": format!("[system] {text}")},
    })
}

/// The message of a durable execution failure row, as the live
/// `session.execution.failed` event carries it.
pub(super) fn execution_failure(message: &Value) -> Option<&str> {
    if message.get("type").and_then(Value::as_str) != Some("system")
        || message.pointer("/metadata/executionFailure") != Some(&Value::Bool(true))
    {
        return None;
    }
    let text = message.get("text").and_then(Value::as_str)?;
    Some(text.strip_prefix("Execution failed: ").unwrap_or(text))
}

pub(super) fn finish_stop(finish: Option<&str>, fallback: &'static str) -> &'static str {
    match finish {
        Some("length") => "max_tokens",
        Some("content-filter") => "refusal",
        _ => fallback,
    }
}

pub(super) fn failure_stop(error_type: Option<&str>) -> Option<&'static str> {
    match error_type {
        Some("aborted") => Some("cancelled"),
        Some("provider.content-filter") => Some("refusal"),
        _ => None,
    }
}

/// Whether `row` opens a turn: a user's input, or a wake. Mail and other
/// synthetic inputs continue the turn they join.
pub(in crate::acp) fn opens_turn(row: &Value) -> bool {
    match row.get("type").and_then(Value::as_str) {
        Some("user") => true,
        Some("synthetic") => row
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(grapt_types::inbox::is_wake_input),
        Some(_) | None => false,
    }
}

/// The newest page of `state`'s durable history, newest first.
pub(in crate::acp) fn newest_history(state: &AttachedSession) -> Result<WireRequest, RpcFault> {
    newest_of(&state.id)
}

/// The same of any Session's.
pub(in crate::acp) fn newest_of(session: &SessionId) -> Result<WireRequest, RpcFault> {
    Ok(route::history(session)
        .map_err(remote)?
        .with_query("order", "desc")
        .with_query("limit", "50"))
}

pub(in crate::acp) fn remote(error: crate::ApiClientError) -> RpcFault {
    RpcFault::internal(format!("ordinary API request failed: {error}"))
}
