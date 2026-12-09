// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: direct-child routing through the durable operation owner.

use super::*;
use grapt_session::subagent::OperationStatus;

pub(super) const INTERRUPT_AGENT_TOOL: &str = "interrupt_agent";
pub(super) const INTERRUPT_AGENT_DESCRIPTION: &str = "Interrupt a direct child by agent_id; returns prior durable status. Running interruption is asynchronous; settled children stay settled.";

tool_arguments! {
    pub(super) struct InterruptAgentArguments => INTERRUPT_AGENT_TOOL {
        required target: NonEmptyString,
    }
}

pub(super) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, AgentInterruptError> {
    let args: InterruptAgentArguments = decode_tool_input(input)?;
    if args.target.as_str().len() > 512 {
        return Err(AgentInterruptError::TargetTooLong);
    }
    let child: SessionId = args
        .target
        .into_inner()
        .parse()
        .map_err(AgentInterruptError::InvalidChild)?;
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        target: EffectTarget::AgentInterrupt {
            child: child.clone(),
        },
        action: INTERRUPT_AGENT_TOOL.into(),
        resource: child.as_str().to_owned(),
    })
}

pub(super) fn run(
    seam: &crate::dogfood::subagent::ChildSeam,
    parent: &SessionId,
    child: &SessionId,
) -> Result<Vec<u8>, AgentInterruptError> {
    let application = seam
        .get()
        .ok_or(AgentInterruptError::Unbound)?
        .upgrade()
        .ok_or(AgentInterruptError::ApplicationGone)?;
    let context = crate::dogfood::subagent::interrupt_target_context(&application, parent, child)
        .map_err(AgentInterruptError::Context)?;
    application.agent_activity.send_replace(());
    let previous_status = match &context.status {
        OperationStatus::Admitted => "admitted",
        OperationStatus::Running(_) => {
            let execution = application
                .executor
                .active_executions()
                .into_iter()
                .find(|(session, _)| session == child)
                .map(|(_, execution)| execution)
                .ok_or(AgentInterruptError::ExecutionChanging)?;
            application
                .executor
                .interrupt(child, Some(&execution))
                .map_err(AgentInterruptError::Interrupt)?;
            "running"
        }
        OperationStatus::Terminal(terminal) => terminal.status_str(),
        OperationStatus::ExternallyAmbiguous(_) => "externally-ambiguous",
    };
    serde_json::to_vec(&serde_json::json!({
        "agent_id": child.as_str(),
        "previous_status": previous_status,
    }))
    .map_err(AgentInterruptError::Json)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum AgentInterruptError {
    #[error("agent target exceeds 512 bytes")]
    TargetTooLong,
    #[error("the child execution seam was never bound")]
    Unbound,
    #[error("the application is gone; the child cannot be interrupted")]
    ApplicationGone,
    #[error("the child's execution is changing; retry after its next status update")]
    ExecutionChanging,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("invalid child agent id: {0}")]
    InvalidChild(#[source] <SessionId as std::str::FromStr>::Err),
    #[error("{0}")]
    Context(#[source] crate::dogfood::subagent::ChildControlError),
    #[error("{0}")]
    Interrupt(#[source] crate::dogfood::session_status::ActiveExecutionError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_requires_an_exact_bounded_child_address() -> Result<(), String> {
        for raw in [
            "{}".to_owned(),
            r#"{"target":""}"#.to_owned(),
            r#"{"target":"not-a-session"}"#.to_owned(),
            r#"{"target":"ses_child","parent":"ses_foreign"}"#.to_owned(),
            serde_json::json!({"target": format!("ses_{}", "a".repeat(512))}).to_string(),
        ] {
            let input =
                BoundedToolInput::new(raw.into_bytes()).map_err(|error| error.to_string())?;
            assert!(prepare(Path::new("/tmp"), &input).is_err());
        }
        let input = BoundedToolInput::new(br#"{"target":"ses_child"}"#.to_vec())
            .map_err(|error| error.to_string())?;
        assert!(prepare(Path::new("/tmp"), &input).is_ok());
        Ok(())
    }
}
