//! Tool-triggered subagent operations executed above `tools` via the assembly tool port.

use std::sync::Arc;
use std::time::Duration;

use grapt_api::wire::WireId;
use grapt_api::SealedPrincipal;
use grapt_runtime::ToolCancellation;
use grapt_session::subagent::{
    OperationStatus, SubagentCancelReason, SubagentMode, SubagentTerminal,
};
use grapt_types::{AgentId, SessionId, SubagentOperationId, ToolCallId};

use super::{
    admit, admit_with_options, completed, interrupt_target_context, run_child, settle,
    ChildAdmissionError, ChildControlError, ChildOptions, ChildOutcome, ServerApplication,
    SettleOnDrop, SpawnCustodyError,
};
use crate::application::tool_seam::{SpawnAgentTask, SubagentTask};

/// A child that exceeds this finite budget is stopped, and its call fails with
/// what the child had written.
const SUBAGENT_BUDGET: Duration = Duration::from_secs(1_800);

fn subagent_budget() -> Duration {
    #[cfg(feature = "loopback-provider-testkit")]
    if let Some(raw) = std::env::var_os("GRAPT_SUBAGENT_BUDGET_MS") {
        if let Some(ms) = raw.to_str().and_then(|value| value.parse::<u64>().ok()) {
            return Duration::from_millis(ms).min(SUBAGENT_BUDGET);
        }
    }
    SUBAGENT_BUDGET
}

/// Why no background child was started, with private values masked: hooks and
/// other callers read it as it is.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct SpawnRefused(String);

pub(crate) async fn run_spawn(
    application: Arc<ServerApplication>,
    parent: &SessionId,
    agent: &AgentId,
    principal: &SealedPrincipal,
    call: &ToolCallId,
    task: &SpawnAgentTask,
    credential_environment: &[String],
) -> Result<Vec<u8>, SpawnRefused> {
    let credentials = credential_environment;
    start_spawn(
        application,
        parent,
        agent,
        principal,
        call,
        task,
        credentials,
    )
    .await
    .map_err(|error| SpawnRefused(crate::tools::redact_report(&error.to_string(), credentials)))
}

async fn start_spawn(
    application: Arc<ServerApplication>,
    parent: &SessionId,
    agent: &AgentId,
    principal: &SealedPrincipal,
    call: &ToolCallId,
    task: &SpawnAgentTask,
    credential_environment: &[String],
) -> Result<Vec<u8>, SpawnOpError> {
    let failed = |error: &SpawnOpError| SubagentTerminal::Failed {
        error: crate::tools::redact_report(&error.to_string(), credential_environment),
    };
    let request = serde_json::from_value(serde_json::json!({
        "text": task.message,
        "delivery": "steer",
        "resume": true,
    }))
    .map_err(SpawnOpError::Request)?;
    let mut options = ChildOptions::new(SubagentMode::Background);
    if let Some(turns) = task.fork_turns {
        options = options.with_history_before(call.clone(), turns);
    }
    let (mut custody, options) =
        SettleOnDrop::begin(application.clone(), parent.clone(), options, task.worktree)
            .await
            .map_err(SpawnOpError::Custody)?;
    let admitted = admit_with_options(
        &application,
        parent,
        task.agent_type.as_ref().unwrap_or(agent),
        &task.task_name,
        Some(call.clone()),
        &options,
    )
    .map_err(SpawnOpError::Admission)?;
    custody.admitted(admitted.operation.clone());
    let directory = task
        .worktree
        .then(|| application.get_record(&admitted.session))
        .transpose()
        .map_err(SpawnOpError::ChildRecord)?
        .map(|record| record.placement.directory().to_owned());
    let child = WireId::parse(admitted.session.as_str().to_owned())
        .ok_or(SpawnOpError::InvalidChildAddress)?;
    if !super::verify_recovered_sign_in(&application, admitted.recovered_sign_in.as_ref()) {
        let error = SpawnOpError::SignInChanged;
        custody
            .fail(failed(&error))
            .await
            .map_err(SpawnOpError::Settlement)?;
        return Err(error);
    }
    let execution = application
        .mint_execution()
        .map_err(|error| SpawnOpError::ExecutionId(error.to_string()))?;
    if let Err(error) = application
        .submit_child_prompt(principal.clone(), child, request, execution)
        .await
    {
        let error = SpawnOpError::Submission(error);
        custody
            .fail(failed(&error))
            .await
            .map_err(SpawnOpError::Settlement)?;
        return Err(error);
    }
    custody.release();
    let mut result = serde_json::json!({
        "agent_id": admitted.session.as_str(),
        "operation_id": admitted.operation.as_str(),
    });
    if let Some(directory) = directory {
        result["directory"] = directory.into();
    }
    serde_json::to_vec(&result).map_err(SpawnOpError::Json)
}

#[derive(Debug, thiserror::Error)]
enum SpawnOpError {
    #[error("the admitted child has an invalid address")]
    InvalidChildAddress,
    #[error("{0}")]
    Request(#[source] serde_json::Error),
    #[error("{0}")]
    Custody(#[source] SpawnCustodyError),
    #[error("{0}")]
    Admission(#[source] ChildAdmissionError),
    #[error("{0}")]
    ChildRecord(#[source] crate::application::WriterRefusal),
    #[error("{0}")]
    ExecutionId(String),
    #[error("{0}")]
    Settlement(#[source] SpawnCustodyError),
    #[error("{0}")]
    Json(#[source] serde_json::Error),
    #[error("the background child could not start: {0:?}")]
    Submission(grapt_api::wire::SessionPromptApplicationError),
    #[error("the connection sign-in changed before child dispatch; choose a model with /model")]
    SignInChanged,
}

pub(crate) async fn run_delegation(
    application: Arc<ServerApplication>,
    parent: &SessionId,
    agent: &AgentId,
    principal: &SealedPrincipal,
    call: &ToolCallId,
    task: SubagentTask<'_>,
    cancellation: &ToolCancellation,
) -> Result<Vec<u8>, DelegationOpError> {
    let admitted = admit(&application, parent, agent, task.text, Some(call.clone()))
        .map_err(DelegationOpError::Admission)?;
    let mask = |text: &str| crate::tools::redact_report(text, task.credential_environment);

    let settlement = SettleDelegationOnDrop {
        application: &application,
        parent,
        cancellation,
        operation: &admitted.operation,
        armed: std::cell::Cell::new(true),
    };

    let outcome =
        if !super::verify_recovered_sign_in(&application, admitted.recovered_sign_in.as_ref()) {
            ChildOutcome::Failed(
                "the connection sign-in changed before child dispatch; choose a model with /model"
                    .into(),
            )
        } else {
            run_child(
                &application,
                principal.clone(),
                parent,
                &admitted.session,
                task.text,
                subagent_budget(),
                cancellation,
            )
            .await
        }
        // A reason can quote the provider, and is both recorded and reported.
        .masked(mask);

    let artifacts = application
        .executor
        .artifacts()
        .for_session(&admitted.session);
    let terminal = match &outcome {
        ChildOutcome::Answered(answer) => completed(&artifacts, &admitted.session, answer)
            .unwrap_or_else(|error| SubagentTerminal::Failed {
                error: mask(&error.to_string()),
            }),
        unfinished => unfinished_terminal(unfinished),
    };
    let is_completed = matches!(terminal, SubagentTerminal::Completed { .. });
    settle(&application, &admitted.operation, &terminal).map_err(DelegationOpError::Settlement)?;
    settlement.disarm();

    let ChildOutcome::Answered(answer) = outcome else {
        // A cancelled parent call has nobody left to read a report.
        let report = if cancellation.cancelled_by().is_some() {
            None
        } else {
            let credentials = task.credential_environment;
            Some(super::partial_report(&application, &admitted.session, credentials).await)
        };
        return Err(DelegationOpError::ChildUnfinished(unfinished_message(
            &outcome, &admitted, report,
        )));
    };
    if !is_completed {
        return Err(DelegationOpError::OutputUnrecorded);
    }
    Ok(answer.into_bytes())
}

/// What the parent model reads for a helper that did not finish: why, where its
/// work is, and what it had written. Both quoted parts are masked already.
fn unfinished_message(
    outcome: &ChildOutcome,
    admitted: &super::AdmittedChild,
    report: Option<String>,
) -> String {
    let mut message = grapt_engine::continuation::tool_policies::helper_failure(
        outcome.reason(),
        &admitted.session,
        &admitted.operation,
    );
    if let Some(report) = report {
        message.push_str("\npartial report (unfinished work, not a final answer):\n");
        message.push_str(&report);
    }
    message
}

fn unfinished_terminal(outcome: &ChildOutcome) -> SubagentTerminal {
    match outcome {
        ChildOutcome::Cancelled(_) => {
            SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted)
        }
        ChildOutcome::Budget(error) | ChildOutcome::Failed(error) => SubagentTerminal::Failed {
            error: error.clone(),
        },
        ChildOutcome::Answered(answer) => SubagentTerminal::Failed {
            error: format!("an answered child reached the unfinished terminal: {answer}"),
        },
    }
}

struct SettleDelegationOnDrop<'a> {
    application: &'a ServerApplication,
    parent: &'a SessionId,
    cancellation: &'a ToolCancellation,
    operation: &'a SubagentOperationId,
    armed: std::cell::Cell<bool>,
}

impl SettleDelegationOnDrop<'_> {
    fn disarm(&self) {
        self.armed.set(false);
    }
}

impl Drop for SettleDelegationOnDrop<'_> {
    fn drop(&mut self) {
        if !self.armed.get() {
            return;
        }
        let stopped = super::parent_out_of_time(self.application, self.parent, self.cancellation);
        let terminal = if stopped {
            // As the child's own record has it: a time limit, and no interrupt.
            SubagentTerminal::Failed {
                error: super::PARENT_OUT_OF_TIME.to_owned(),
            }
        } else {
            SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted)
        };
        let _settled = settle(self.application, self.operation, &terminal);
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DelegationOpError {
    #[error("the child answered but its output could not be recorded")]
    OutputUnrecorded,
    #[error("{0}")]
    Admission(#[source] ChildAdmissionError),
    #[error("{0}")]
    Settlement(#[source] crate::execution_types::SpawnSettlementWriteError),
    #[error("{0}")]
    ChildUnfinished(String),
}

pub(crate) fn run_interrupt(
    application: &ServerApplication,
    parent: &SessionId,
    child: &SessionId,
) -> Result<Vec<u8>, InterruptOpError> {
    let context =
        interrupt_target_context(application, parent, child).map_err(InterruptOpError::Context)?;
    application.coordination.notify_activity();
    let previous_status = match &context.status {
        OperationStatus::Admitted => "admitted",
        OperationStatus::Running(_) => {
            let execution = application
                .executor
                .active_executions()
                .into_iter()
                .find(|(session, _)| session == child)
                .map(|(_, execution)| execution)
                .ok_or(InterruptOpError::ExecutionChanging)?;
            application
                .executor
                .interrupt(child, Some(&execution))
                .map_err(InterruptOpError::Interrupt)?;
            "running"
        }
        OperationStatus::Terminal(terminal) => terminal.status_str(),
        OperationStatus::ExternallyAmbiguous(_) => "externally-ambiguous",
    };
    serde_json::to_vec(&serde_json::json!({
        "agent_id": child.as_str(),
        "previous_status": previous_status,
    }))
    .map_err(InterruptOpError::Json)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum InterruptOpError {
    #[error("the child's execution is changing; retry after its next status update")]
    ExecutionChanging,
    #[error("{0}")]
    Context(#[source] ChildControlError),
    #[error("{0}")]
    Interrupt(#[source] crate::session_status::ActiveExecutionError),
    #[error("{0}")]
    Json(#[source] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The name says nothing of a secret; only the workspace's configuration does.
    #[test]
    fn a_configured_credential_is_masked_in_what_is_recorded_and_reported(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let secret = std::env::var("CARGO_MANIFEST_DIR")?;
        let raw = format!("the provider refused {secret} twice");
        let admitted = super::super::AdmittedChild {
            session: "ses_child".parse()?,
            operation: SubagentOperationId::new("sop_child").ok_or("operation")?,
            recovered_sign_in: None,
        };
        for (names, shown) in [
            (vec![], true),
            (vec!["CARGO_MANIFEST_DIR".to_owned()], false),
        ] {
            let mask = |text: &str| crate::tools::redact_report(text, &names);
            for outcome in [
                ChildOutcome::Failed(raw.clone()),
                ChildOutcome::Budget(raw.clone()),
            ] {
                let outcome = outcome.masked(mask);
                let recorded = format!("{:?}", unfinished_terminal(&outcome));
                let reported = unfinished_message(&outcome, &admitted, None);
                for text in [recorded, reported] {
                    assert_eq!(text.contains(&secret), shown, "{text}");
                    assert_eq!(text.contains("refused [private] twice"), !shown, "{text}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_cancelled_child_is_recorded_as_cancelled_and_not_as_a_failure() {
        for cancelled in [
            ChildOutcome::Cancelled("the parent was interrupted (User)".to_owned()),
            ChildOutcome::Cancelled("the parent's execution ended before its child did".to_owned()),
        ] {
            assert_eq!(
                unfinished_terminal(&cancelled),
                SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted),
                "{cancelled:?}"
            );
        }
        for failed in [
            ChildOutcome::Failed("provider refused".to_owned()),
            ChildOutcome::Budget("stopped at its time limit".to_owned()),
        ] {
            assert_eq!(
                unfinished_terminal(&failed),
                SubagentTerminal::Failed {
                    error: failed.reason().to_owned(),
                }
            );
        }
    }
}
