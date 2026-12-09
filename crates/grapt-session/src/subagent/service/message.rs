// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: durable inbox admission and bounded family validation.

use super::*;
use grapt_store::{agent_message::AgentMessage, session_tool_identity};
use grapt_store::{AggregateId, AppendInput, Appended, GovernedTransaction, HeldWriters};
use grapt_types::{EventVersion, ToolExecution};
use rusqlite::OptionalExtension;

const MAX_STORED_MAIL_BYTES: i64 = 397_312;

#[derive(Debug)]
pub struct AgentMessageRequest<'a> {
    pub sender: &'a SessionId,
    pub target: &'a SessionId,
    pub call: &'a ToolCallId,
    pub text: &'a str,
    pub created_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMessageReceipt {
    pub input: MessageId,
    pub seq: u64,
}

fn refused(reason: impl Into<String>) -> SubagentError {
    SubagentError::AgentMessage {
        reason: reason.into(),
    }
}

fn root(conn: &rusqlite::Connection, session: &SessionId) -> Result<SessionId, SubagentError> {
    let mut current = session.clone();
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..32 {
        if current.as_str().len() > 512 || !seen.insert(current.clone()) {
            return Err(refused("agent family has an oversized address or a cycle"));
        }
        match reads::child_context_within(conn, &current)? {
            Some(context) => current = context.parent,
            None => return Ok(current),
        }
    }
    Err(refused("agent family exceeds 32 levels"))
}

pub(super) fn authorize(
    conn: &rusqlite::Connection,
    sender: &SessionId,
    target: &SessionId,
) -> Result<(), SubagentError> {
    if root(conn, sender)? != root(conn, target)? {
        return Err(refused("the target is outside this agent family"));
    }
    Ok(())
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

/// A read-only check before the product elects the recipient's writer.
/// Admission repeats it under its immediate transaction.
pub fn authorize_message_on(
    store: &EventStore,
    sender: &SessionId,
    target: &SessionId,
) -> Result<(), SubagentError> {
    authorize(store.connection(), sender, target)
}

/// Queue one non-user message and refuse cancelled mail, including cancellation while SQLite admits the
/// write or prepares its projections.
pub fn send_message_unless_cancelled_on(
    store: &mut EventStore,
    request: &AgentMessageRequest<'_>,
    cancelled: impl Fn() -> bool,
) -> Result<AgentMessageReceipt, SubagentError> {
    let cancellation = || refused("cancelled before admission");
    if cancelled() {
        return Err(cancellation());
    }
    validate_request(request)?;
    let held = store.held_writers();
    let tx = store.governed_transaction()?;
    let receipt = admit_message_within(&tx, &held, request, "send_message")?;
    tx.commit_unless_cancelled(cancelled)?
        .ok_or_else(cancellation)?
        .discard();
    Ok(receipt)
}

pub(super) fn admit_message_within(
    tx: &GovernedTransaction<'_>,
    held: &HeldWriters,
    request: &AgentMessageRequest<'_>,
    tool: &str,
) -> Result<AgentMessageReceipt, SubagentError> {
    validate_request(request)?;
    let aggregate = AggregateId::Session(request.target.clone());
    let writer = held
        .token(&aggregate)
        .map_err(SubagentError::AgentMessageWrite)?;
    authorize(tx, request.sender, request.target)?;
    let source = source(tx, request.sender, request.call, tool)?;
    let input: MessageId = format!("msg_agent_mail_{}", source.as_str())
        .parse()
        .map_err(|source| SubagentError::AgentMessageIdentity {
            context: "mail identity",
            source,
        })?;
    let event: EventId = format!("evt_agent_message_{}", source.as_str())
        .parse()
        .map_err(|source| SubagentError::AgentMessageIdentity {
            context: "mail event identity",
            source,
        })?;
    let message = AgentMessage {
        session: request.target.clone(),
        input: input.clone(),
        sender: request.sender.clone(),
        call: request.call.clone(),
        text: request.text.to_owned(),
    };
    let data = message.encode();
    AgentMessage::decode(&data).map_err(SubagentError::AgentMessageDecode)?;
    let existing: Option<(Option<String>, Option<String>, i64)> = tx.query_row(
        "SELECT CASE WHEN length(CAST(aggregate_id AS BLOB))<=512 THEN aggregate_id END,
                CASE WHEN length(CAST(data AS BLOB))<=?2 THEN data END, seq
             FROM event WHERE id=?1 AND aggregate_family='session' AND type='session.input.admitted.1'",
        rusqlite::params![event.as_str(), MAX_STORED_MAIL_BYTES], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).optional()?;
    if let Some((target, raw, seq)) = existing {
        let prior: serde_json::Value = serde_json::from_str(
            &raw.ok_or_else(|| refused("prior agent message exceeds its bound"))?,
        )
        .map_err(|source| SubagentError::AgentMessageJson {
            context: "",
            source,
        })?;
        if target.as_deref() != Some(request.target.as_str()) || prior != data {
            return Err(refused(
                "the sender call already queued a different message",
            ));
        }
        let seq = u64::try_from(seq).map_err(|_| refused("negative mail sequence"))?;
        return Ok(AgentMessageReceipt { input, seq });
    }
    let usage = tx.query_row(
        "SELECT COUNT(*), COALESCE(SUM(length(CAST(e.data AS BLOB))),0) FROM event e
             WHERE e.aggregate_family='session' AND e.aggregate_id=?1 AND e.type='session.input.admitted.1'
             AND json_extract(e.data,'$.input.type')='agent-message'
             AND NOT EXISTS(SELECT 1 FROM event c WHERE c.id='evt_agent_mail_' || json_extract(e.data,'$.inputID'))",
        [request.target.as_str()], |row| Ok((row.get::<_, i64>(0)?,row.get::<_, i64>(1)?)));
    let (count, bytes) = match usage {
        Ok(usage) => usage,
        Err(source) if crate::stored_json::is_malformed(&source) => {
            return Err(target_mail_json_error(tx, request.target, source)?);
        }
        Err(source) => return Err(source.into()),
    };
    let encoded = serde_json::to_vec(&data).map_err(|source| SubagentError::AgentMessageJson {
        context: "",
        source,
    })?;
    if !(0..64).contains(&count)
        || usize::try_from(bytes)
            .ok()
            .and_then(|bytes| bytes.checked_add(encoded.len()))
            .is_none_or(|bytes| bytes > 1024 * 1024)
    {
        return Err(SubagentError::AgentMailboxFull);
    }
    let appended = EventStore::append_within(
        tx,
        AppendInput {
            id: &event,
            aggregate,
            writer,
            kind_name: "session.input.admitted",
            version: EventVersion::new(1).ok_or_else(|| refused("mail version"))?,
            created_ms: request.created_ms,
            data: &data,
        },
        &mut [&mut crate::inbox::InboxProjector],
    )
    .map_err(SubagentError::AgentMessageWrite)?;
    let seq = match appended {
        Appended::Committed { seq } | Appended::Idempotent { seq } => seq,
    };
    Ok(AgentMessageReceipt { input, seq })
}

// SQLite detects malformed JSON in the aggregate query before returning a row.
// Read one bounded witness from the same transaction to keep the parser cause.
fn target_mail_json_error(
    tx: &GovernedTransaction<'_>,
    target: &SessionId,
    sqlite: rusqlite::Error,
) -> Result<SubagentError, rusqlite::Error> {
    let data: Option<Vec<u8>> = tx
        .query_row(
            "SELECT CAST(data AS BLOB)
             FROM event WHERE aggregate_family='session' AND aggregate_id=?1
               AND type='session.input.admitted.1'
               AND CASE WHEN length(CAST(data AS BLOB))<=?2 THEN json_error_position(data)>0 END
             ORDER BY seq LIMIT 1",
            rusqlite::params![target.as_str(), MAX_STORED_MAIL_BYTES],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(data) = data {
        if let Err(source) = serde_json::from_slice::<serde_json::Value>(&data) {
            return Ok(SubagentError::TargetMailJson(source));
        }
    }
    Ok(SubagentError::TargetMailSqliteJson(sqlite))
}
