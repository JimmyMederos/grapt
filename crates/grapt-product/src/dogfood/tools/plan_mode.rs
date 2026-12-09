//! Admission for Plan mode's native exploration tools.

use super::*;
use grapt_permission::session_mode::{GitInspection, REFUSAL};

pub(super) fn allows_tool(tool: &str) -> bool {
    matches!(
        tool,
        READ_TOOL
            | READ_LINES_TOOL
            | LIST_TOOL
            | GLOB_TOOL
            | GREP_TOOL
            | HISTORY_TOOL
            | PLAN_TOOL
            | SHELL_TOOL
            | image::TOOL
            | web::FETCH_TOOL
            | ask::TOOL
    ) || tool == read_history::TOOL
        || tool == agents::LIST_AGENTS_TOOL
}

pub(super) fn prepare_git(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, mcp_call::EffectFailure> {
    let args: ShellArguments = decode_input_typed(input).map_err(|error| {
        mcp_call::EffectFailure::from_source(ToolFailureReason::EffectFailed, error)
    })?;
    let inspection = GitInspection::parse(args.command.as_str())
        .filter(|_| args.msys_unconfined != Some(true))
        .ok_or_else(|| mcp_call::EffectFailure::new(ToolFailureReason::PlanMode, REFUSAL.into()))?;
    let resource = path_text(root);
    Ok(PreparedEffect {
        capability: filesystem_capability(EffectClass::FilesystemRead, &resource, false),
        target: EffectTarget::PlanGit(inspection),
        action: READ_TOOL.into(),
        resource,
    })
}

pub(super) async fn run_git(
    root: &Path,
    inspection: GitInspection,
    cancellation: &grapt_runtime::ToolCancellation,
) -> Result<Vec<u8>, mcp_call::EffectFailure> {
    let mut cancellation = cancellation.clone();
    tokio::select! {
        result = crate::dogfood::workspace_diff::inspect_git(root, inspection) => {
            result.map_err(|error| {
                mcp_call::EffectFailure::from_source(ToolFailureReason::EffectFailed, error)
            })
        }
        _ = cancellation.changed() => Err("Git inspection interrupted".into()),
    }
}
