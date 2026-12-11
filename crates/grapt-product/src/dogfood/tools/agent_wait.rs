// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: durable result checks and bounded advisory activity.

use super::*;
use crate::dogfood::writer_observation::{
    Observation, ObservationLimit, Stop, WriterObservationError,
};

pub(super) const WAIT_AGENT_TOOL: &str = "wait_agent";
pub(super) const WAIT_AGENT_DESCRIPTION: &str = "Wait for mail, input or timeout_ms (default 30000, range 1000–60000). Results/messages arrive automatically.";

tool_arguments! {
    pub(super) struct WaitAgentArguments => WAIT_AGENT_TOOL {
        optional timeout_ms: BoundedU64<1000, 60000>,
    }
}

pub(super) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, ToolInputError> {
    let args: WaitAgentArguments = decode_tool_input(input)?;
    let resolved = ResolvedCapability::new(
        EffectClass::ToolInvoke,
        None,
        FilesystemAuthority::new(Vec::new(), Vec::new(), protected_paths(root)),
        EgressAuthority::default(),
        RealizedEnforcement::HarnessOnly,
    );
    Ok(PreparedEffect {
        capability: CapabilityId::derive(&resolved),
        target: EffectTarget::AgentWait {
            timeout_ms: args.timeout_ms.map_or(30000, BoundedU64::get),
        },
        action: WAIT_AGENT_TOOL.into(),
        resource: "agent mailbox activity".into(),
    })
}

pub(in crate::dogfood) async fn run(
    seam: &crate::dogfood::subagent::ChildSeam,
    parent: &SessionId,
    timeout_ms: u64,
    cancellation: &ToolCancellation,
) -> Result<Vec<u8>, AgentWaitError> {
    let application = seam
        .get()
        .ok_or(AgentWaitError::Unbound)?
        .upgrade()
        .ok_or(AgentWaitError::ApplicationGone)?;
    // Subscribe before the durable read: a later change either appears in that
    // read or remains an unseen advisory. Advisories never own mailbox truth.
    let mut activity = application.agent_activity.subscribe();
    let gateway = application.control_gateway();
    let limit = ObservationLimit::new(
        tokio::time::Instant::now() + Duration::from_millis(timeout_ms),
        cancellation,
    );
    let (message, timed_out) = loop {
        let target = parent.clone();
        let stop = match application
            .writer_observations
            .observe(&gateway, &limit, move |inbox, cancelled| {
                observe(inbox, &target, cancelled)
            })
            .await?
        {
            Observation::Ready(Some(message)) => break (message, false),
            Observation::Ready(None) => tokio::select! {
                biased;
                stop = limit.wait() => stop,
                changed = activity.changed() => {
                    changed.map_err(AgentWaitError::Activity)?;
                    continue;
                }
            },
            Observation::Stopped(stop) => stop,
        };
        match stop {
            Stop::Deadline => break ("Wait timed out.", true),
            Stop::Cancelled(_) => {
                return Err(AgentWaitError::Cancelled);
            }
        }
    };
    serde_json::to_vec(&serde_json::json!({"message":message,"timed_out":timed_out}))
        .map_err(AgentWaitError::Json)
}

fn observe(
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    parent: &SessionId,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<&'static str>, MailObservationError> {
    match crate::stateengine::agent_mail::reconcile_on(inbox.store_mut(), parent, cancelled)? {
        Some(true) => return Ok(Some("Wait completed.")),
        None => return Ok(None),
        Some(false) => {}
    }
    inbox
        .pending_inputs(parent)
        .map(|inputs| (!inputs.is_empty()).then_some("Wait interrupted by new input."))
        .map_err(MailObservationError::PendingInput)
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum AgentWaitError {
    #[error("the child execution seam was never bound")]
    Unbound,
    #[error("the application is gone; agent mail is unavailable")]
    ApplicationGone,
    #[error("agent wait cancelled")]
    Cancelled,
    #[error("agent activity is unavailable")]
    Activity(#[source] tokio::sync::watch::error::RecvError),
    #[error("{0}")]
    Observation(#[from] WriterObservationError<MailObservationError>),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum MailObservationError {
    #[error("{0}")]
    Reconcile(#[from] crate::stateengine::agent_mail::AgentMailError),
    #[error("{0}")]
    PendingInput(#[from] grapt_session::inbox::InboxError),
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timeout_and_argument_bounds_are_explicit() -> Result<(), String> {
        for raw in [
            r#"{"timeout_ms":0}"#,
            r#"{"timeout_ms":60001}"#,
            r#"{"timeout_ms":null}"#,
            r#"{"timeout_ms":-1}"#,
            r#"{"target":"ses_foreign"}"#,
        ] {
            let input = BoundedToolInput::new(raw.as_bytes().to_vec())
                .map_err(|error| error.to_string())?;
            assert!(prepare(Path::new("/tmp"), &input).is_err());
        }
        for raw in ["{}", r#"{"timeout_ms":1000}"#, r#"{"timeout_ms":60000}"#] {
            let input = BoundedToolInput::new(raw.as_bytes().to_vec())
                .map_err(|error| error.to_string())?;
            assert!(prepare(Path::new("/tmp"), &input).is_ok());
        }
        Ok(())
    }
}
