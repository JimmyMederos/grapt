//! Dispatching the `subagent` tool: admit a child, run it, settle the operation.

use super::*;

tool_arguments! {
    pub(super) struct SubagentArguments => SUBAGENT_TOOL {
        required task: NonEmptyString,
    }
}

/// Wire decoder for `subagent` / `Agent`: keeps `SubagentArguments`'s published
/// `canonical@1` schema byte-identical (`task` only) while accepting optional
/// nullable `agent_type` injected by `anthropic@1` (`Agent.subagent_type`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubagentInput {
    task: NonEmptyString,
    #[serde(default)]
    agent_type: Option<NonEmptyString>,
}

pub(super) fn prepare_subagent(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, DelegationError> {
    let args: SubagentInput = decode_tool_input(input)?;
    if args.task.as_str().trim().is_empty() {
        return Err(DelegationError::BlankTask);
    }
    let agent_type = args
        .agent_type
        .as_ref()
        .map(|raw| {
            let trimmed = raw.as_str().trim();
            if !crate::agent_definitions::valid_name(trimmed) {
                return Err(DelegationError::InvalidAgentType(trimmed.to_owned()));
            }
            AgentId::new(trimmed.to_owned())
                .ok_or_else(|| DelegationError::InvalidAgentType(trimmed.to_owned()))
        })
        .transpose()?;
    let resource = match &agent_type {
        Some(role) => format!("{}: {}", role.as_str(), args.task.as_str()),
        None => args.task.as_str().to_owned(),
    };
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
            agent_type,
        },
        action: SUBAGENT_TOOL.to_owned(),
        resource,
    })
}

pub(super) async fn run_subagent(
    seam: &crate::application::tool_seam::ChildSeam,
    scope: &runtime_context::CallScope,
    agent_type: Option<&AgentId>,
    call: &ToolCallId,
    task: crate::application::tool_seam::SubagentTask<'_>,
    cancellation: &ToolCancellation,
) -> Result<Vec<u8>, DelegationError> {
    let port = seam.port().ok_or(DelegationError::Unbound)?;
    let agent = agent_type.unwrap_or(&scope.agent);
    let (parent, principal) = (&scope.session, &scope.principal);
    port.delegate_subagent(parent, agent, principal, call, task, cancellation)
        .await
        .map_err(DelegationError::Port)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum DelegationError {
    #[error("subagent task must not be empty")]
    BlankTask,
    #[error("invalid subagent role `{0}`")]
    InvalidAgentType(String),
    #[error("the child execution seam was never bound")]
    Unbound,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Port(#[from] crate::application::tool_seam::ToolPortError),
}
