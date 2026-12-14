// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: durable inbox admission and bounded family validation.
//! What an agent message must be before either path admits it: a bounded
//! request, sent from a local tool call whose canonical manifest names it.
//! Direct mail and a followup wake check the same two facts.

use super::*;
use grapt_store::session_tool_identity;
use grapt_types::ToolExecution;

#[derive(Debug)]
pub struct AgentMessageRequest<'a> {
    pub sender: &'a SessionId,
    pub target: &'a SessionId,
    pub call: &'a ToolCallId,
    pub text: &'a str,
    pub created_ms: i64,
}

pub(super) fn refused(reason: impl Into<String>) -> SubagentError {
    SubagentError::AgentMessage {
        reason: reason.into(),
    }
}

pub(super) fn source(
    conn: &rusqlite::Connection,
    sender: &SessionId,
    call: &ToolCallId,
    tool: &str,
) -> Result<EventId, SubagentError> {
    if call.as_str().len() > 512 {
        return Err(refused("sender call exceeds 512 bytes"));
    }
    let mut query = conn.prepare(
        "SELECT CASE WHEN length(CAST(id AS BLOB))<=480 THEN id END,
            CASE WHEN length(CAST(type AS BLOB))<=256 THEN type END,
            CASE WHEN length(CAST(data AS BLOB))<=16384 THEN data END
         FROM event WHERE aggregate_family='session' AND aggregate_id=?1
            AND type LIKE 'session.tool.input.started.%'
            AND CASE WHEN json_valid(data) THEN json_extract(data,'$.callID')=?2 ELSE 1 END
         ORDER BY seq LIMIT 2",
    )?;
    let mut rows = query.query((sender.as_str(), call.as_str()))?;
    let row = rows
        .next()?
        .ok_or_else(|| refused("the sender call has no canonical manifest"))?;
    let id: Option<String> = row.get(0)?;
    let kind: Option<String> = row.get(1)?;
    let raw: Option<String> = row.get(2)?;
    let version = match kind.as_deref() {
        Some("session.tool.input.started.1") => 1,
        Some("session.tool.input.started.2") => 2,
        _ => return Err(refused("the sender manifest has an unknown version")),
    };
    let data =
        serde_json::from_str(&raw.ok_or_else(|| refused("sender manifest exceeds its bound"))?)
            .map_err(|source| SubagentError::AgentMessageJson {
                context: "sender manifest JSON: ",
                source,
            })?;
    let identity = session_tool_identity::decode(version, &data)
        .map_err(SubagentError::AgentMessageManifest)?;
    if identity.session != *sender
        || identity.call != *call
        || identity.tool.as_str() != tool
        || identity.execution != ToolExecution::Local
    {
        return Err(refused(
            "sender manifest does not name this local message call",
        ));
    }
    if rows.next()?.is_some() {
        return Err(refused("the sender call has repeated manifests"));
    }
    id.ok_or_else(|| refused("sender manifest identity exceeds its bound"))?
        .parse()
        .map_err(|source| SubagentError::AgentMessageIdentity {
            context: "sender manifest identity",
            source,
        })
}

pub(super) fn validate_request(request: &AgentMessageRequest<'_>) -> Result<(), SubagentError> {
    if request.text.len() > grapt_store::agent_message::MAX_TEXT_BYTES
        || request.text.trim().is_empty()
        || request.sender.as_str().len() > 512
        || request.target.as_str().len() > 512
        || request.call.as_str().len() > 512
        || request.created_ms < 0
    {
        return Err(SubagentError::InvalidAgentMessage);
    }
    Ok(())
}
