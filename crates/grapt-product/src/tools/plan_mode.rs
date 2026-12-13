//! Admission for Plan mode's native exploration tools. Planning reads the
//! workspace, so no tool here may send data off the machine: `web_fetch`
//! would carry whatever the agent read to any URL it names.

use super::*;
use grapt_permission::session_mode::GitInspection;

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
            | documents::READ_PDF_TOOL
            | documents::READ_NOTEBOOK_TOOL
            | ask::TOOL
    ) || tool == read_history::TOOL
        || tool == agents::LIST_AGENTS_TOOL
        || tool == memory::TOOL
}

pub(super) fn prepare_git(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, PreparationError> {
    let args: ShellArguments = decode_tool_input(input).map_err(PreparationError::native)?;
    let inspection = GitInspection::parse(args.command.as_str())
        .filter(|_| args.msys_unconfined != Some(true))
        .ok_or(PreparationError::PlanMode)?;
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
        result = crate::workspace_diff::inspect_git(root, inspection) => {
            result.map_err(|error| {
                mcp_call::EffectFailure::from_source(ToolFailureReason::EffectFailed, error)
            })
        }
        _ = cancellation.changed() => Err("Git inspection interrupted".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planning_offers_reads_but_no_network_egress() {
        assert!(allows_tool(READ_TOOL) && allows_tool(GREP_TOOL));
        assert!(!allows_tool(web::FETCH_TOOL));
    }
}
