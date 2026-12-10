//! The `data` law of the members whose payload the frozen record shapes.
//!
//! Each check runs once, at the envelope edge, before any fold can apply a
//! frame to a view; a malformed member is refused under its own error.
use super::{ContractError, EventMember};
use serde_json::{Map, Value};

/// Every member-specific check `member`'s payload must pass, in order.
pub(super) fn check(member: EventMember, data: &Value) -> Result<(), ContractError> {
    if member == EventMember::ToolProgress {
        serde_json::from_value::<grapt_api::wire::ToolProgressData>(data.clone())
            .map_err(|_| ContractError::ToolProgressMalformed)?;
    }
    if member == EventMember::SessionStatus {
        session_status(data)?;
    }
    if member == EventMember::MailAttention {
        mail_attention(data)?;
    }
    if member == EventMember::ContinuityAttention {
        let table = data
            .as_object()
            .filter(|v| v.len() == 2)
            .ok_or(ContractError::ContinuityAttentionMalformed)?;
        session_and_status(
            table,
            ContractError::ContinuityAttentionMalformed,
            |status| {
                serde_json::from_value::<grapt_api::wire::ContinuityAttentionInfo>(status).is_ok()
            },
        )?;
    }
    if member.is_tool_hint() {
        tool_hint(data)?;
    }
    Ok(())
}

/// The frozen record requires BOTH fields: a status edge with no session
/// cannot be attributed, and a fold that applied it to whichever view was
/// open would report one session's quiescence for another.
fn session_status(data: &Value) -> Result<(), ContractError> {
    let table = data
        .as_object()
        .ok_or(ContractError::SessionStatusMalformed)?;
    // The identity is REQUIRED and TYPED, not merely present: the presence check
    // admitted `null` and numbers, which decoded to `session_id: None` and let a
    // projection fold mutate whichever view it was applied to. The same wire
    // helper the generic path uses refuses them here, where the member names them.
    session_and_status(table, ContractError::SessionStatusMalformed, |status| {
        serde_json::from_value::<grapt_api::wire::SessionStatusInfo>(status).is_ok()
    })
}

fn mail_attention(data: &Value) -> Result<(), ContractError> {
    let table = data
        .as_object()
        .filter(|v| v.len() == 2 || (v.len() == 3 && v.contains_key("staleSince")))
        .ok_or(ContractError::MailAttentionMalformed)?;
    if table
        .get("staleSince")
        .is_some_and(|value| value.as_f64().is_none_or(|since| !since.is_finite()))
    {
        return Err(ContractError::MailAttentionMalformed);
    }
    session_and_status(table, ContractError::MailAttentionMalformed, |status| {
        serde_json::from_value::<grapt_api::wire::MailAttentionInfo>(status).is_ok()
    })
}

/// A typed `sessionID` and a `status` that `decodes`, else `refused`.
fn session_and_status(
    table: &Map<String, Value>,
    refused: ContractError,
    decodes: impl FnOnce(Value) -> bool,
) -> Result<(), ContractError> {
    let Some(session) = table.get("sessionID").and_then(Value::as_str) else {
        return Err(refused);
    };
    if crate::identity::session_id(session).is_err() {
        return Err(refused);
    }
    let Some(status) = table.get("status").cloned() else {
        return Err(refused);
    };
    if decodes(status) {
        Ok(())
    } else {
        Err(refused)
    }
}

fn tool_hint(data: &Value) -> Result<(), ContractError> {
    let call = data
        .get("callID")
        .and_then(Value::as_str)
        .ok_or(ContractError::ToolHintMalformed)?;
    crate::identity::tool_call_id(call).map_err(|_| ContractError::ToolHintMalformed)?;
    if data.get("sessionID").and_then(Value::as_str).is_none() {
        return Err(ContractError::ToolHintMalformed);
    }
    Ok(())
}
