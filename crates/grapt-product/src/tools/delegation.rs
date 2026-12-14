//! Dispatching the `subagent` tool: admit a child, run it, settle the operation.

use super::*;

tool_arguments! {
    pub(super) struct SubagentArguments => SUBAGENT_TOOL {
        required task: NonEmptyString,
    }
}

pub(super) fn prepare_subagent(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, DelegationError> {
    let args: SubagentArguments = decode_tool_input(input)?;
    if args.task.as_str().trim().is_empty() {
        return Err(DelegationError::BlankTask);
    }
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        target: EffectTarget::Subagent {
            task: args.task.as_str().to_owned(),
        },
        action: SUBAGENT_TOOL.to_owned(),
        resource: args.task.as_str().to_owned(),
    })
}

pub(super) async fn run_subagent(
    seam: &crate::application::tool_seam::ChildSeam,
    parent: &SessionId,
    agent: &AgentId,
    principal: &SealedPrincipal,
    call: &ToolCallId,
    task: &str,
    cancellation: &ToolCancellation,
) -> Result<Vec<u8>, DelegationError> {
    let port = seam.port().ok_or(DelegationError::Unbound)?;
    port.delegate_subagent(parent, agent, principal, call, task, cancellation)
        .await
        .map_err(DelegationError::Port)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum DelegationError {
    #[error("subagent task must not be empty")]
    BlankTask,
    #[error("the child execution seam was never bound")]
    Unbound,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Port(#[from] crate::application::tool_seam::ToolPortError),
}
