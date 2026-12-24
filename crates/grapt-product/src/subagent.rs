//! Typed subagent admission and execution through the existing Session owner.
//!
//! Admission selects empty or forked conversation with parent lineage. Foreground operations
//! deliver tool results; background operations deliver typed inbox facts.

#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use grapt_session::subagent::service as subagent_service;
use grapt_session::subagent::SubagentMode;
#[cfg(test)]
use grapt_types::ClockAuthority;
use grapt_types::{AgentId, SessionId, SubagentOperationId, ToolCallId};

use crate::application::{
    writer_observation::{Observation, ObservationLimit, Stop, WriterObservationError},
    ServerApplication,
};

mod admission;
mod custody;
#[cfg(test)]
mod limit_tests;
mod placement;
#[cfg(test)]
mod reader_tests;
pub(crate) mod tool_ops;
use crate::execution_types::StopReason;
pub(crate) use crate::subagent_lifecycle::{ChildControlError, ChildOutcome, ChildOutputError};
pub(crate) use admission::{admit_with_options, ChildAdmissionError, ChildOptions};
pub(crate) use custody::{SettleOnDrop, SpawnCustodyError};

/// One admitted subagent operation and the Session it will run in.
pub(crate) type RecoveredSignIn = (grapt_types::ProviderId, grapt_platform::SignInStamp);

#[derive(Debug, Clone)]
pub(crate) struct AdmittedChild {
    /// The child's own Session. Distinct from the operation address, and never
    /// a substitute for it.
    pub session: SessionId,
    /// The durable operation address.
    pub operation: SubagentOperationId,
    /// Present when a history-bearing child recovered a retired model, binding
    /// dispatch to the same account sign-in that authorized recovery.
    pub(crate) recovered_sign_in: Option<RecoveredSignIn>,
}

/// Admit a foreground child in its parent's directory.
pub(crate) fn admit(
    application: &ServerApplication,
    parent: &SessionId,
    agent: &AgentId,
    description: &str,
    tool_call: Option<ToolCallId>,
) -> Result<AdmittedChild, ChildAdmissionError> {
    admit_with_options(
        application,
        parent,
        agent,
        description,
        tool_call,
        &ChildOptions::new(SubagentMode::Foreground),
    )
}

/// The model one child runs on.
pub(crate) struct ChildRouting {
    /// Selected on the child Session; `None` leaves it on the configured target,
    /// exactly where an unselected parent runs.
    pub(crate) selection: Option<serde_json::Value>,
    /// The resolved target recorded on the admission.
    pub(crate) target: Option<grapt_types::ModelRef>,
    /// Sign-in provenance when a history-bearing selection recovered a retired model.
    pub(crate) recovered_sign_in: Option<RecoveredSignIn>,
}

pub(crate) fn verify_recovered_sign_in(
    application: &ServerApplication,
    guard: Option<&RecoveredSignIn>,
) -> bool {
    let Some((provider, stamp)) = guard else {
        return true;
    };
    application
        .providers
        .snapshot()
        .live
        .as_ref()
        .is_some_and(|live| live.matches_sign_in(provider, stamp))
}

/// Explicit Subagent model selection wins, then the named definition's model,
/// then the parent's target. Unusable selections refuse before creating a child.
/// A definition or parent model whose listing retired it recovers on the same
/// connection, as the parent's own prompts do; an explicit one stays strict.
/// Whatever carries the parent's conversation moves only when the parent's
/// history began after that connection's current sign-in: the parent's own
/// model, and a definition model when the child forks the parent's history.
/// Only a child starting with no conversation recovers its definition model
/// without that check. A refused recovery refuses the child, so nothing is
/// persisted on it.
pub(crate) fn child_routing(
    application: &ServerApplication,
    parent: &SessionId,
    parent_model: Option<&serde_json::Value>,
    definition_model: Option<&serde_json::Value>,
    forks_history: bool,
) -> Result<ChildRouting, ChildAdmissionError> {
    let target = parent.clone();
    let explicit = application
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            grapt_session::selection::subagent_model(inbox.store().connection(), &target)
        })?
        .map_err(ChildAdmissionError::ReadModelSelection)?;
    let generation = application.providers.snapshot();
    let (selection, recovered_sign_in) = match explicit {
        Some(model) => {
            let model =
                crate::application::selection::resolve_model_in(&generation.catalog, &model)
                    .map_err(|error| {
                        ChildAdmissionError::ExplicitModelSelection(error.to_string())
                    })?;
            (Some(model), None)
        }
        None => {
            use crate::providers::generation::SelectionOrigin;
            let parent_began = || {
                let parent = parent.clone();
                application
                    .control_gateway()
                    .exclusive_blocking(move |inbox| {
                        crate::application::selection::history_began(inbox.store(), &parent)
                    })
                    .ok()
                    .flatten()
            };
            let inherited = SelectionOrigin::History(&parent_began);
            let candidate = match (definition_model, parent_model) {
                (Some(model), _) if forks_history => Some((model, inherited)),
                (Some(model), _) => Some((model, SelectionOrigin::Fresh)),
                (None, Some(model)) => Some((model, inherited)),
                (None, None) => None,
            };
            let (recovered, guard) = match candidate {
                Some((model, origin)) => match generation.live.as_ref() {
                    Some(live) => {
                        let (next, stamp) = live.recovered_with_stamp(model, origin);
                        (Some(next), stamp)
                    }
                    None => (Some(model.clone()), None),
                },
                None => (None, None),
            };
            let resolved = recovered
                .map(|model| {
                    crate::application::selection::resolve_model_in(&generation.catalog, &model)
                })
                .transpose()
                .map_err(|error| ChildAdmissionError::ModelSelection(error.to_string()))?;
            (resolved, guard)
        }
    };
    let target = match generation.live.as_ref() {
        Some(live) => {
            let issued = live
                .targets
                .selected(&live.selection_or_configured(selection.as_ref()))
                .and_then(|targets| targets.issue())
                .map_err(|error| {
                    ChildAdmissionError::ResolveModelTarget(
                        crate::execution_port::ExecutionPortError::Execution(Box::new(error)),
                    )
                })?;
            Some(issued.model_ref().clone())
        }
        None => application
            .executor
            .session_target(selection.as_ref())
            .map_err(ChildAdmissionError::ResolveModelTarget)?,
    };
    Ok(ChildRouting {
        selection,
        target,
        recovered_sign_in,
    })
}

#[cfg(test)]
pub(crate) fn claim_single_prompt(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<(), ChildControlError> {
    crate::subagent_lifecycle::claim_single_prompt(
        &application.control_gateway(),
        &application.clock,
        application.coordination.runtime_generation,
        session,
    )
}

pub(crate) fn interrupt_target_context(
    application: &ServerApplication,
    parent: &SessionId,
    child: &SessionId,
) -> Result<grapt_session::subagent::ChildOperationContext, ChildControlError> {
    crate::subagent_lifecycle::interrupt_target_context(
        &application.control_gateway(),
        &application.clock,
        &application.coordination.wake_slots,
        parent,
        child,
    )
}

pub(crate) fn settle(
    application: &ServerApplication,
    operation: &SubagentOperationId,
    terminal: &grapt_session::subagent::SubagentTerminal,
) -> Result<(), super::execution_types::SpawnSettlementWriteError> {
    crate::subagent_lifecycle::settle(
        &application.control_gateway(),
        &application.clock,
        &application.coordination.agent_activity,
        operation,
        terminal,
    )
}

pub(crate) fn completed(
    artifacts: &grapt_store::artifact::FilesystemArtifactStore,
    child: &SessionId,
    answer: &str,
) -> Result<grapt_session::subagent::SubagentTerminal, ChildOutputError> {
    crate::subagent_lifecycle::completed(artifacts, child, answer)
}

pub(crate) fn child_output_for_execution(
    application: &ServerApplication,
    child: &SessionId,
    execution: &grapt_types::ExecutionId,
) -> Result<String, ChildOutcome> {
    crate::subagent_lifecycle::child_output_for_execution(
        &application.inbox_gateway(),
        &application.clock,
        &application.ids,
        child,
        execution,
        |child, candidate| {
            application
                .assistant_json(child, candidate)
                .map_err(|error| ChildOutcome::Failed(error.to_string()))
        },
    )
}

/// What a child that did not answer had written, as its parent reads it.
pub(crate) async fn partial_report(
    application: &ServerApplication,
    child: &SessionId,
    credentials: &[String],
) -> String {
    let (app, owner) = (application.clone(), child.clone());
    let credentials = credentials.to_vec();
    let report = tokio::task::spawn_blocking(move || {
        crate::subagent_lifecycle::partial_report(
            &app.inbox_gateway(),
            &app.clock,
            &app.ids,
            &owner,
            |payload| {
                app.read_artifact(payload)
                    .map_err(|error| ChildOutcome::Failed(error.to_string()))
            },
            |text| crate::tools::redact_report(text, &credentials),
        )
    })
    .await;
    match report {
        Ok(Ok(report)) => report,
        Ok(Err(error)) => format!("The partial report could not be read: {}", error.reason()),
        Err(error) => format!("The partial report could not be read: {error}"),
    }
}

/// How often the child's liveness is re-read while waiting for its terminal.
const CHILD_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// How long a child stopped at its time limit has to record what it did.
const TIME_LIMIT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// How often a parent waiting on a live child tells its viewers so. A viewer
/// takes a longer silence for a stalled run.
const WAIT_PULSE: std::time::Duration = std::time::Duration::from_secs(10);

/// A missed advisory changes nothing: the child's terminal is what is awaited.
fn publish_wait_pulse(application: &ServerApplication, parent: &SessionId) {
    use grapt_api::wire::{DogfoodEvent, FiniteF64, LiveEvent, SessionProgressData, WireId};
    use grapt_types::{ClockAuthority as _, IdAuthority as _};
    let (Some(id), Ok(created), Some(session_id)) = (
        WireId::parse(format!("evt_{}", application.ids.mint().as_str())),
        FiniteF64::try_new(application.clock.now().as_millis() as f64),
        WireId::parse(parent.as_str().to_owned()),
    ) else {
        return;
    };
    let event = DogfoodEvent::SessionProgress(LiveEvent::new(
        id,
        created,
        SessionProgressData { session_id },
    ));
    let _published = application.hub.publish(&event);
}

/// Run one admitted child to its terminal, and hand back what it produced.
///
/// ## Why this waits, and on what
///
/// The prompt future is NOT the answer. It resolves on custody acceptance —
/// the execution owner submits an owned task and reports back once it has taken
/// custody, after which runtime and Step terminals own the outcome. Settling a
/// foreground operation on that would report a child as finished the instant it
/// started, and the tool would return an empty result as a success.
///
/// Wait for the exact initial execution's durable terminal. Live projection
/// alone misses fast runs and may already describe a human followup instead.
/// Capacity remains a synchronous refusal; no inbox lock survives a poll.
pub(crate) async fn run_child(
    application: &ServerApplication,
    principal: grapt_api::SealedPrincipal,
    parent: &SessionId,
    child: &SessionId,
    prompt: &str,
    budget: std::time::Duration,
    cancellation: &grapt_runtime::ToolCancellation,
) -> ChildOutcome {
    match waited(
        application,
        principal,
        parent,
        child,
        prompt,
        budget,
        cancellation,
    )
    .await
    {
        Ok(answer) => ChildOutcome::Answered(answer),
        Err(outcome) => outcome,
    }
}

/// The wait itself. Its `Err` IS the outcome, so every exit is classified where
/// it is decided rather than re-derived from a message later.
async fn waited(
    application: &ServerApplication,
    principal: grapt_api::SealedPrincipal,
    parent: &SessionId,
    child: &SessionId,
    prompt: &str,
    budget: std::time::Duration,
    cancellation: &grapt_runtime::ToolCancellation,
) -> Result<String, ChildOutcome> {
    use grapt_api::wire::WireId;

    let request = crate::application::support::decode(serde_json::json!({
        "text": prompt,
        "delivery": "steer",
        "resume": true,
    }))
    .map_err(|error| ChildOutcome::Failed(format!("child prompt is invalid: {error}")))?;
    let addressed: WireId<SessionId> = WireId::parse(child.as_str().to_owned())
        .ok_or_else(|| ChildOutcome::Failed("child session id is invalid".to_owned()))?;

    let execution = application
        .mint_execution()
        .map_err(|error| ChildOutcome::Failed(error.to_string()))?;
    application
        .submit_child_prompt(principal, addressed, request, execution.clone())
        .await
        .map_err(|error| ChildOutcome::Failed(format!("the child was not admitted: {error:?}")))?;
    settled_answer(application, parent, child, execution, budget, cancellation).await
}

/// Wait for `execution` to settle, stop it once `budget` has passed, and read
/// what it answered.
async fn settled_answer(
    application: &ServerApplication,
    parent: &SessionId,
    child: &SessionId,
    execution: grapt_types::ExecutionId,
    budget: std::time::Duration,
    cancellation: &grapt_runtime::ToolCancellation,
) -> Result<String, ChildOutcome> {
    // Bounded. A child that never settles must fail this call rather than hold
    // the parent's Step open forever — and under a gate, a deadlock has to
    // surface as a failure rather than as a hang.
    let mut limit = ObservationLimit::new(tokio::time::Instant::now() + budget, cancellation);
    // Set once the limit has passed: whether the limit is what stops the child.
    let mut stopped_by_limit = None;
    let mut pulse = tokio::time::interval_at(tokio::time::Instant::now() + WAIT_PULSE, WAIT_PULSE);
    pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Parent liveness still covers cancellation when its tool future survives.
    // A durable terminal below handles a child too fast to observe live.
    let parent_execution = live_execution(application, parent);

    // Dropping a parent tool cancels only the execution it started. A human
    // may already have started a successor in the same child Session.
    let cancel = CancelChildOnDrop {
        application,
        parent,
        child,
        execution: &execution,
        cancellation,
        out_of_time: std::cell::Cell::new(false),
        armed: std::cell::Cell::new(true),
    };
    loop {
        if parent_execution.is_some() && live_execution(application, parent) != parent_execution {
            // The Step that asked for this child is gone, so its answer can no
            // longer be delivered to anyone. Stop waiting; the guard cancels.
            return Err(cancelled_child(cancellation.cancelled_by()));
        }
        let stop = match settled_execution(application, child, &execution, &limit)
            .await
            .map_err(|error| ChildOutcome::Failed(error.to_string()))?
        {
            Observation::Ready(true) => break,
            Observation::Ready(false) => tokio::select! {
                biased;
                stop = limit.wait() => stop,
                _ = pulse.tick() => {
                    publish_wait_pulse(application, parent);
                    continue;
                }
                () = tokio::time::sleep(CHILD_POLL) => continue,
            },
            Observation::Stopped(stop) => stop,
        };
        match stop {
            Stop::Cancelled(source) => return Err(cancelled_child(source)),
            Stop::Deadline if stopped_by_limit == Some(true) => return Err(over_budget(budget)),
            Stop::Deadline if stopped_by_limit == Some(false) => {
                return Err(ChildOutcome::Cancelled(
                    "the child execution was interrupted".to_owned(),
                ));
            }
            // The child records its own stop, and why, before its parent is
            // answered. A refusal means it settled first, or has not started:
            // its own terminal, read next, says what became of it.
            Stop::Deadline => {
                cancel.out_of_time.set(true);
                let executor = &application.executor;
                let taken = executor.shutdown(child, &execution, StopReason::TimeLimit);
                // Whoever stopped it first is who stopped it.
                stopped_by_limit = Some(taken.is_err() || executor.stopped_at_time_limit(child));
                limit = ObservationLimit::new(
                    tokio::time::Instant::now() + TIME_LIMIT_GRACE,
                    cancellation,
                );
            }
        }
    }

    // Settled on its own: there is nothing left to cancel, and interrupting a
    // Session that has already finished would publish an interruption that did
    // not happen.
    cancel.disarm();
    let app = application.clone();
    let child = child.clone();
    let execution = execution.clone();
    let answer =
        tokio::task::spawn_blocking(move || child_output_for_execution(&app, &child, &execution))
            .await
            .map_err(|error| ChildOutcome::Failed(format!("child output task failed: {error}")))?;
    let answer = match answer {
        // It finished as its time ran out: an answer is an answer.
        Ok(answer) => answer,
        // Its own record says what stopped it, whatever this wait asked for.
        Err(ChildOutcome::Budget(_)) => return Err(over_budget(budget)),
        Err(outcome) => return Err(outcome),
    };
    if answer.trim().is_empty() {
        return Err(ChildOutcome::Failed(
            "the child settled without producing an answer".into(),
        ));
    }
    Ok(answer)
}

fn over_budget(budget: std::time::Duration) -> ChildOutcome {
    ChildOutcome::Budget(format!(
        "the helper was stopped at its time limit of {} seconds; the user did not interrupt it",
        budget.as_secs_f64()
    ))
}

/// Why a helper stopped whose parent, a helper itself, ran out of time.
const PARENT_OUT_OF_TIME: &str =
    "the helper was stopped with its parent, which reached its time limit; the user did not interrupt it";

fn cancelled_child(source: Option<grapt_types::InterruptionSource>) -> ChildOutcome {
    use grapt_types::InterruptionSource as Source;
    match source {
        Some(Source::TimeLimit) => ChildOutcome::Budget(PARENT_OUT_OF_TIME.to_owned()),
        Some(source @ (Source::User | Source::ManagedShutdown)) => {
            ChildOutcome::Cancelled(format!("the parent was interrupted ({source:?})"))
        }
        None => {
            ChildOutcome::Cancelled("the parent's execution ended before its child did".to_owned())
        }
    }
}

/// Whether `parent`, a helper itself, is stopping at its own time limit.
fn parent_out_of_time(
    application: &ServerApplication,
    parent: &SessionId,
    cancellation: &grapt_runtime::ToolCancellation,
) -> bool {
    cancellation.cancelled_by() == Some(grapt_types::InterruptionSource::TimeLimit)
        || application.executor.stopped_at_time_limit(parent)
}

/// Cancellation follows the original execution, never a later human followup.
struct CancelChildOnDrop<'a> {
    application: &'a ServerApplication,
    parent: &'a SessionId,
    child: &'a SessionId,
    execution: &'a grapt_types::ExecutionId,
    cancellation: &'a grapt_runtime::ToolCancellation,
    /// The child's own limit has passed, so no later stop is a user's.
    out_of_time: std::cell::Cell<bool>,
    armed: std::cell::Cell<bool>,
}

impl CancelChildOnDrop<'_> {
    fn disarm(&self) {
        self.armed.set(false);
    }
}

impl Drop for CancelChildOnDrop<'_> {
    fn drop(&mut self) {
        if !self.armed.get() {
            return;
        }
        // The refusal is deliberately not propagated: this runs on a drop path,
        // including one where the parent's Step no longer exists to be told.
        // A child that had already stopped refuses here, which is the outcome
        // this wanted anyway.
        let executor = &self.application.executor;
        if self.out_of_time.get()
            || parent_out_of_time(self.application, self.parent, self.cancellation)
        {
            // This helper or the one that asked for it ran out of time: no user
            // stopped it.
            let _stopped = executor.shutdown(self.child, self.execution, StopReason::TimeLimit);
        } else {
            let _cancelled = executor.interrupt(self.child, Some(self.execution));
        }
    }
}

/// The execution running for one Session right now, if any.
///
/// The tool and active-session API read the same live execution registry.
fn live_execution(
    application: &ServerApplication,
    session: &SessionId,
) -> Option<grapt_types::ExecutionId> {
    application
        .executor
        .active_executions()
        .into_iter()
        .find(|(held, _)| held == session)
        .map(|(_, execution)| execution)
}

/// Poll without blocking the async tool on an inbox owned by the child.
/// A closed observation is final even if a successor is already active.
async fn settled_execution(
    application: &ServerApplication,
    child: &SessionId,
    execution: &grapt_types::ExecutionId,
    limit: &ObservationLimit,
) -> Result<Observation<bool>, WriterObservationError<grapt_session::execution::ExecutionError>> {
    let child = child.clone();
    let execution = execution.clone();
    application
        .store
        .observe(limit, move |inbox, _| {
            let observations =
                grapt_session::execution::read(inbox.store().connection(), &child, &execution)?;
            Ok(observations.last().is_some_and(|row| row.outcome.is_some()))
        })
        .await
}

#[cfg(test)]
pub(crate) fn child_output(
    application: &ServerApplication,
    child: &SessionId,
    admitted_seq: u64,
    mode: SubagentMode,
) -> Result<String, ChildOutcome> {
    crate::subagent_lifecycle::child_output(
        &application.inbox_gateway(),
        &application.clock,
        &application.ids,
        child,
        admitted_seq,
        mode,
        |child, candidate| {
            application
                .assistant_json(child, candidate)
                .map_err(|error| ChildOutcome::Failed(error.to_string()))
        },
    )
}

#[cfg(test)]
#[path = "subagent_tests.rs"]
mod tests;
