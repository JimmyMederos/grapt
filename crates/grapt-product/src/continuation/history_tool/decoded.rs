use super::ToolHistoryError;
use crate::continuation::*;

pub(in crate::continuation) fn permission_calls(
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

pub(in crate::continuation) fn tool_identities(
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

pub(in crate::continuation) fn merge_identities(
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

/// The identity and the ask recorded for one call must name the same tool.
pub(super) fn ensure_paired(
    identity: Option<&ToolIdentity>,
    permission: Option<&PermissionCall>,
) -> Result<(), ToolHistoryError> {
    match identity.zip(permission) {
        Some((identity, ask)) if !tool_matches_permission(&identity.tool, &ask.tool) => {
            Err(ToolHistoryError::IdentityPermissionConflict)
        }
        _ => Ok(()),
    }
}

/// Whether a recorded ask belongs to the tool call it names: its own name, or
/// an action `tools::prepare_effect` asks its calls under, read back by
/// `continuation::tool_name` (`fs.modify` reads as `edit`; a missing path asks
/// as a `list` of its parent; plan mode asks its read-only Git `shell` as
/// `read`). A missing pair refuses every replay of the call.
fn tool_matches_permission(tool: &ToolName, action: &ToolName) -> bool {
    use grapt_permission::SANDBOX_MSYS_ACTION as MSYS;
    tool == action
        || matches!(
            (tool.as_str(), action.as_str()),
            ("read_history", "history")
                | ("view_image" | "read_pdf" | "read_notebook", "read")
                | ("read" | "read_lines" | "glob" | "grep", "list")
                | ("apply_patch", "patch")
                | ("edit_notebook", "edit")
                | ("web_fetch", "webfetch")
                | ("memory", "memory.read" | "memory.write")
                | ("exec_command", "shell")
                | ("shell", "read")
                | ("request_sandbox_access", "sandbox.write")
                | ("exec_command" | "shell" | "request_sandbox_access", MSYS)
                | ("write_stdin", "shell" | "shell.poll")
        )
}

#[cfg(test)]
mod permission_pair_tests {
    use super::tool_matches_permission;
    use crate::continuation::ToolName;

    /// Every action a native tool asks under replays; foreign or crossed
    /// pairs stay a conflict.
    #[test]
    fn every_native_ask_replays_and_foreign_pairs_conflict() -> Result<(), String> {
        let msys = grapt_permission::SANDBOX_MSYS_ACTION;
        for (tool, action, expected) in [
            ("web_fetch", "webfetch", true),
            ("memory", "memory.read", true),
            ("memory", "memory.write", true),
            ("edit_notebook", "edit", true),
            ("grep", "list", true),
            ("read", "list", true),
            ("request_sandbox_access", msys, true),
            ("apply_patch", "patch", true),
            ("read_history", "history", true),
            ("write_stdin", "shell.poll", true),
            ("exec_command", "shell", true),
            ("shell", "read", true),
            ("exec_command", "read", false),
            ("web_fetch", "read", false),
            ("mcp.web_fetch", "webfetch", false),
            ("memory", "edit", false),
            ("list", "read", false),
            ("exec_command", "shell.poll", false),
            ("mcp.apply_patch", "patch", false),
            ("plugin.apply_patch", "patch", false),
            ("apply_patch", "read", false),
            ("write_stdin", "read", false),
            ("mcp_stdio", "shell.poll", false),
            ("read_history", "read", false),
            ("mcp.read_history", "history", false),
        ] {
            let name = ToolName::new(tool).ok_or("tool")?;
            let action = ToolName::new(action).ok_or("action")?;
            assert_eq!(
                tool_matches_permission(&name, &action),
                expected,
                "{tool} {action:?}"
            );
        }
        Ok(())
    }
}
