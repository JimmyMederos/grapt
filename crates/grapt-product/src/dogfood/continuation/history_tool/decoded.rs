use super::ToolHistoryError;
use crate::dogfood::continuation::*;

pub(in crate::dogfood::continuation) fn permission_calls(
    rows: Vec<(u64, String)>,
    reused: &super::ReusedCalls,
) -> Result<Vec<PermissionCall>, ToolHistoryError> {
    let mut calls: Vec<PermissionCall> = Vec::new();
    for (seq, data) in rows {
        let value = serde_json::from_str(&data).map_err(ToolHistoryError::AskJson)?;
        let event = PermissionEvent::decode("permission.asked", 2, &value)
            .map_err(ToolHistoryError::AskDecode)?
            .ok_or(ToolHistoryError::UndecodedAsk)?;
        let PermissionEvent::Asked {
            action,
            coordinates,
            ..
        } = event
        else {
            continue;
        };
        let Some(coordinates) = coordinates else {
            continue;
        };
        let Some(source) = coordinates.source else {
            continue;
        };
        let Some((message, call)) = tool_source(&source)? else {
            continue;
        };
        let call = reused.label(&call, seq);
        if calls.iter().any(|existing| existing.call == call) {
            return Err(ToolHistoryError::DuplicateAsk(call));
        }
        let tool = tool_name(&action, &call)?;
        calls.push(PermissionCall {
            input: message,
            call,
            tool,
        });
    }
    Ok(calls)
}

pub(in crate::dogfood::continuation) fn tool_identities(
    session: &SessionId,
    rows: Vec<(u64, String)>,
    version: u32,
    reused: &super::ReusedCalls,
) -> Result<Vec<ToolIdentity>, ToolHistoryError> {
    let mut identities: Vec<ToolIdentity> = Vec::new();
    for (seq, raw) in rows {
        let value = serde_json::from_str(&raw).map_err(ToolHistoryError::IdentityJson)?;
        let data = grapt_store::event::session_tool_identity::decode(version, &value)
            .map_err(ToolHistoryError::IdentityDecode)?;
        if data.session != *session {
            return Err(ToolHistoryError::ForeignIdentity);
        }
        let call = reused.label(&data.call, seq);
        if identities.iter().any(|held| held.call == call) {
            return Err(ToolHistoryError::DuplicateIdentity);
        }
        identities.push(ToolIdentity {
            seq,
            message: data.message,
            call,
            tool: ToolName::new(data.tool.as_str()).ok_or(ToolHistoryError::InvalidToolName)?,
            execution: data.execution,
            explicit_execution: version == 2,
        });
    }
    Ok(identities)
}

pub(in crate::dogfood::continuation) fn merge_identities(
    mut local: Vec<ToolIdentity>,
    hosted: Vec<ToolIdentity>,
    maximum: usize,
) -> Result<Vec<ToolIdentity>, ToolHistoryError> {
    if local.len().saturating_add(hosted.len()) > maximum {
        return Err(ToolHistoryError::IdentityRowBound);
    }
    for identity in hosted {
        if local.iter().any(|held| held.call == identity.call) {
            return Err(ToolHistoryError::DuplicateVersionedIdentity);
        }
        local.push(identity);
    }
    Ok(local)
}
