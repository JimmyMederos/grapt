use super::{LiveExecutor, LiveLocation, PromptPrincipal};
use crate::{execution_types::ExecutionRefusal, session_status::LiveActiveExecutions};
use grapt_api::DogfoodEventHub;
use grapt_runtime::{SessionWriter, SessionWriterError};
use grapt_session::execution::{Failure, Observation, Outcome};
use grapt_session::service_state;
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::{DeterministicAuthorities, ExecutionId, PromptCacheTtl, SessionId};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ObservationPublication {
    Published,
    Unavailable,
}

/// Elect the Session's writer and, for an execution not yet started, commit
/// its lifecycle start in the same transaction: a start the store refuses
/// leaves the writer epoch where it was, never moved without the start. A
/// Session's first turn commits its prompt-cache lifetime there too.
pub(super) async fn elect_and_start(
    location: &LiveLocation,
    session: &SessionId,
    principal: &PromptPrincipal,
    pin: Option<PromptCacheTtl>,
) -> Result<(SessionWriter, Option<Observation>), SessionWriterError> {
    // Called only by the coordinator-owned chain, after its capacity and
    // cancellation channel exist. A wake with no eligible input starts nothing.
    let begin = !principal
        .observed
        .load(std::sync::atomic::Ordering::Acquire);
    elect_and_begin(
        location.access.gateway(),
        (location.access.clock(), location.access.ids()),
        session.clone(),
        principal.execution.clone(),
        (begin, pin),
    )
    .await
}

/// Why the writes joined to an election refused.
#[derive(Debug, thiserror::Error)]
enum StartError {
    #[error(transparent)]
    Start(#[from] service_state::ServiceStateError),
    #[error(transparent)]
    PromptCache(#[from] grapt_session::selection::SelectionError),
}

pub(super) async fn elect_and_begin(
    gateway: grapt_session::inbox::InboxGateway,
    (clock, ids): (Arc<SystemClock>, Arc<OsRandomIds>),
    session: SessionId,
    execution: ExecutionId,
    (begin, pin): (bool, Option<PromptCacheTtl>),
) -> Result<(SessionWriter, Option<Observation>), SessionWriterError> {
    let (owner, run) = (session.clone(), execution.clone());
    let elected = SessionWriter::elect_with(gateway.clone(), session.clone(), move |tx, writer| {
        let authorities = DeterministicAuthorities::new(&*clock, &*ids);
        if let Some(ttl) = pin {
            grapt_session::selection::pin_prompt_cache_ttl_within(
                tx,
                writer,
                &authorities,
                &owner,
                ttl,
            )?;
        }
        if !begin {
            return Ok::<_, StartError>(None);
        }
        let started =
            service_state::lifecycle::begin_within(tx, writer, &authorities, &owner, &run)?;
        Ok(Some(started))
    })
    .await;
    match elected {
        Err(error) if !error.nothing_committed() => {
            reconcile(gateway, session, execution, begin, error).await
        }
        elected => elected,
    }
}

/// An election whose answer was lost may have committed with its start.
/// One writer job reads the execution's lifecycle and, only if it is still
/// open, holds the writer this instance durably is: a committed start goes on
/// with it. An execution with a durable terminal is never reopened. Every
/// other answer, including a read-back that itself fails, keeps the original
/// uncertain refusal, so an uncertain start never reads as nothing committed.
pub(super) async fn reconcile(
    gateway: grapt_session::inbox::InboxGateway,
    session: SessionId,
    execution: ExecutionId,
    begin: bool,
    error: SessionWriterError,
) -> Result<(SessionWriter, Option<Observation>), SessionWriterError> {
    let owner = session.clone();
    let reclaimed = SessionWriter::reclaim_if(gateway, session, move |tx| {
        let observations = grapt_session::execution::read(tx, &owner, &execution).ok()?;
        if observations
            .iter()
            .any(|observation| observation.outcome.is_some())
        {
            return None;
        }
        // Only a start this election joined is announced; an earlier one was.
        match (begin, observations.into_iter().next()) {
            (false, _) => Some(None),
            (true, started) => started.map(Some),
        }
    })
    .await;
    match reclaimed {
        Ok(Some((writer, started))) => Ok((writer, started)),
        Ok(None) | Err(_) => Err(error),
    }
}

/// Publish a start [`elect_and_start`] committed, once the chain is open.
pub(super) fn announce_start(
    location: &LiveLocation,
    session: &SessionId,
    principal: &PromptPrincipal,
    observation: Option<Observation>,
) {
    let Some(observation) = observation else {
        return;
    };
    principal
        .observed
        .store(true, std::sync::atomic::Ordering::Release);
    match crate::session_status::lifecycle_event(observation) {
        Ok(event) => {
            if let Err(error) = location.hub.publish(&event) {
                location.hub.invalidate_session_because(
                    session,
                    &format!("session {session}: execution start could not be published: {error}"),
                );
            }
        }
        Err(error) => location.hub.invalidate_session_because(
            session,
            &format!("session {session}: execution start could not be projected: {error}"),
        ),
    }
    if let Some(status) = location.active.status_emitter() {
        if let Err(error) = status.publish_current(session, |snapshot| {
            location.active.status_presentation(session, snapshot)
        }) {
            location.hub.invalidate_session_because(
                session,
                &format!("session {session}: status publication unavailable: {error}"),
            );
        }
    }
}

/// Record the MCP sources this turn could not use, when that changed since
/// the Session's last notice. A notice is advisory: one that cannot be
/// written never costs the user the turn.
pub(super) fn record_mcp_notice(
    location: &LiveLocation,
    session: &SessionId,
    execution: &ExecutionId,
    unavailable: Vec<grapt_session::notice::Unavailable>,
) {
    let (session, execution) = (session.clone(), execution.clone());
    let _ = location.access.write_blocking(move |store, authorities| {
        grapt_session::notice::record_mcp_unavailable(
            store,
            authorities,
            &session,
            &execution,
            unavailable,
        )
        .map(drop)
    });
}

/// Name each config key this turn's settings were given that Grapt does not
/// apply, once per Session. Advisory as an MCP notice is: one that cannot be
/// written never costs the user the turn.
pub(super) fn record_config_notices(
    location: &LiveLocation,
    session: &SessionId,
    execution: &ExecutionId,
    compaction: &grapt_extensions::compaction_config::CompactionSettings,
) {
    let ignored: Vec<_> = compaction
        .ignored()
        .map(|ignored| (ignored.key, ignored.reason))
        .collect();
    if ignored.is_empty() {
        return;
    }
    let (session, execution) = (session.clone(), execution.clone());
    let _ = location.access.write_blocking(move |store, authorities| {
        for (key, reason) in ignored {
            let _ = grapt_session::notice::record_config_ignored(
                store,
                authorities,
                &session,
                &execution,
                key,
                reason,
            );
        }
        Ok::<(), std::convert::Infallible>(())
    });
}

#[derive(Debug, thiserror::Error)]
enum QueueNoticeError {
    #[error("testkit: the notice append was refused")]
    TestkitRefusal,
    #[error("{0}")]
    Write(#[from] super::inbox_access::InboxAccessError<grapt_session::notice::NoticeError>),
}

impl LiveExecutor {
    /// A turn blocked before its acknowledgement: the prompt stays admitted
    /// and queued, the acceptance says why, and the Session's history says so
    /// durably when the notice can be written.
    pub(super) fn not_run_yet(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        input: &grapt_types::MessageId,
        started: &crate::execution_started::Started,
        reason: String,
    ) -> Result<Option<super::WakeOutcome>, ExecutionRefusal> {
        let recorded = if notice_append_faulted() {
            Err(QueueNoticeError::TestkitRefusal)
        } else {
            let (session, execution, input, reason) = (
                session.clone(),
                execution.clone(),
                input.clone(),
                reason.clone(),
            );
            self.location
                .access
                .write_blocking(move |store, authorities| {
                    grapt_session::notice::record_not_run_yet(
                        store,
                        authorities,
                        &session,
                        &execution,
                        &input,
                        &reason,
                    )
                    .map(drop)
                })
                .map_err(QueueNoticeError::from)
        };
        // The input is admitted and queued either way, so it is never
        // refused: the acceptance itself carries the
        // reason, and a notice that cannot be written is the server's warning.
        if let Err(error) = recorded {
            crate::diagnostics::report(format!(
                "session {session}: prompt {input} not run yet, and its notice could not be written: {error}"
            ));
        }
        self.active
            .admission_paused(session, execution, input, &reason);
        started.settle_queued(reason.clone());
        self.hub.reconcile_because(
            grapt_api::ReconcileReason::UnpublishedAdvisoryNotice,
            &format!("session {session}: prompt not run yet: {reason}"),
        );
        Ok(None)
    }

    /// Tell the user why an execution stopped on its context, and what to
    /// do next: the model kept repeating what its context already summarized
    /// until the context was full, or its summary of the conversation was
    /// unusable twice. Its failure keeps the standard
    /// context-limit class every build reads; the notice is advisory, as
    /// every notice is.
    pub(super) fn note_context_stop(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        error: &grapt_runtime::CoordinatorError,
    ) {
        let grapt_runtime::CoordinatorError::Context {
            failure, reason, ..
        } = error
        else {
            return;
        };
        let (repeated, what) = match failure {
            grapt_types::ContextFailure::CompactionRepeated => {
                (true, "on a repeating, full context")
            }
            // The coordinator carries the Step's detail after its own
            // "step N failed: <reason>: " label.
            grapt_types::ContextFailure::CompactionNoProgress
                if reason.contains(crate::continuation::REFUSED_SUMMARY) =>
            {
                (false, "on an unusable summary")
            }
            _ => return,
        };
        let (owner, run) = (session.clone(), execution.clone());
        let recorded = self
            .location
            .access
            .write_blocking(move |store, authorities| {
                if repeated {
                    grapt_session::notice::record_context_repeated(store, authorities, &owner, &run)
                        .map(drop)
                } else {
                    grapt_session::notice::record_compaction_failed(
                        store,
                        authorities,
                        &owner,
                        &run,
                    )
                    .map(drop)
                }
            });
        match recorded {
            Ok(()) => self.hub.reconcile_because(
                grapt_api::ReconcileReason::UnpublishedAdvisoryNotice,
                &format!("session {session}: execution stopped {what}"),
            ),
            Err(error) => {
                crate::diagnostics::report(format!(
                    "session {session}: execution {execution} stopped {what}, and its notice could not be written: {error}"
                ));
            }
        }
    }

    /// Record that the service itself stopped `execution`'s turn, so a service
    /// that comes back can offer it again. The advisory record never costs the
    /// turn: a write that fails is a server warning, and the interruption
    /// terminal already committed is what clients read.
    ///
    /// The stop cause is read from the live registry, so this must run while the
    /// execution's active entry still exists: settlement removes it.
    pub(super) fn record_interrupted_turn(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        input: &grapt_types::MessageId,
    ) {
        let Some(stopped) = self.active.shutdown_reason(session, Some(execution)) else {
            return;
        };
        // The user's own stop is theirs: it is never recorded as resumable.
        let Some(by) = stopped.resume_cause() else {
            return;
        };
        let (owner, run, turn) = (session.clone(), execution.clone(), input.clone());
        let recorded = self
            .location
            .access
            .write_blocking(move |store, authorities| {
                grapt_session::interrupted_turn::record_interrupted_turn(
                    store,
                    authorities,
                    &owner,
                    &run,
                    &turn,
                    by,
                    grapt_session::interrupted_turn::Resume::Unsupported,
                )
                .map(drop)
            });
        if let Err(error) = recorded {
            grapt_extensions::server_log::warn(format_args!(
                "session {session}: stopped turn {execution} was not recorded as resumable: {error}"
            ));
            return;
        }
        self.hub.reconcile_because(
            grapt_api::ReconcileReason::UnpublishedAdvisoryNotice,
            &format!("session {session}: the service stopped a running turn"),
        );
    }

    /// Settle this execution's terminal, and record a managed stop as a turn a
    /// later service may offer again.
    ///
    /// The stop cause and the turn's own input are read here, while the active
    /// entry and its principal still exist: [`Self::announce`] settles the entry
    /// away, so a later read could not answer.
    pub(super) fn observe_execution(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        outcome: Option<Outcome>,
        failure: &Failure,
    ) -> Result<ObservationPublication, ExecutionRefusal> {
        let durable = self.record_execution_observation(session, execution, outcome, failure);
        announce(&self.active, &self.hub, session, execution, durable)
    }

    /// Commit the durable execution observation without yet settling the active
    /// registry or publishing the live frame. Terminal settlement commits here
    /// first, finishes advisory follow-ups, and then announces while releasing
    /// wake custody atomically.
    pub(super) fn record_execution_observation(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        outcome: Option<Outcome>,
        failure: &Failure,
    ) -> Result<Observation, ExecutionRefusal> {
        let input = self
            .principals
            .get(session)
            .filter(|principal| principal.execution == *execution)
            .map(|principal| principal.input);
        let committed = {
            let change = match outcome {
                None => grapt_session::execution::Change::Start,
                Some(Outcome::Succeeded) => grapt_session::execution::Change::Succeeded,
                Some(Outcome::Failed) => grapt_session::execution::Change::Failed(failure.clone()),
                Some(Outcome::Interrupted) => grapt_session::execution::Change::Interrupted(
                    self.active
                        .shutdown_reason(session, Some(execution))
                        .map_or(
                            grapt_session::execution::InterruptionReason::User,
                            |reason| reason.durable(),
                        ),
                ),
            };
            let (owner, run, turn) = (session.clone(), execution.clone(), input.clone());
            self.location
                .access
                .write_blocking(move |store, authorities| {
                    let now_ms = authorities.now().as_millis();
                    service_state::lifecycle::record_with(
                        store,
                        authorities,
                        &owner,
                        &run,
                        change,
                        |tx, writer| {
                            if let Some(terminal_outcome) = outcome {
                                grapt_engine::auto_resume::settle_for_execution_within(
                                    tx,
                                    writer,
                                    &owner,
                                    turn.as_ref(),
                                    terminal_outcome,
                                    now_ms,
                                )
                                .map_err(Into::into)
                            } else {
                                Ok(0)
                            }
                        },
                    )
                })
        };
        let (durable, retired_resume_inputs) = match committed {
            Ok((observation, retired)) => (Ok(observation), retired),
            Err(error) => (Err(ExecutionRefusal::run_source(error)), 0),
        };
        if retired_resume_inputs > 0 {
            self.hub.invalidate_session_because(
                session,
                &format!("session {session}: retired settled automatic resume input"),
            );
        }
        if let (Some(input), Some(Outcome::Interrupted)) = (input, outcome) {
            self.record_interrupted_turn(session, execution, &input);
        }
        durable
    }

    pub(crate) fn observe_abandoned(&self, session: &SessionId, execution: &ExecutionId) {
        // No invented Step terminal and no restart authority. A failed store
        // remains a failed store; force clients to reconcile its actual state.
        let _unrecorded =
            self.observe_execution(session, execution, Some(Outcome::Failed), &Failure::Generic);
        self.hub.invalidate_session_because(
            session,
            &format!("session {session}: execution {execution} abandoned"),
        );
    }
}

/// The public class of a failed wake: a coordinator failure mapped to the
/// closed public vocabulary.
///
/// Typed causes the runtime already knows are named; the rest keep the generic
/// text, so no arbitrary runtime or provider string is published.
///
/// This match is deliberately exhaustive over a closed enum. A `_` arm once
/// sent every cause it did not name to `Failure::Generic`, so a variant added
/// later would silently publish the opaque sentence. Naming each one means a new
/// variant fails to compile until someone decides what the reader is told. There
/// is no runtime witness for that: the guarantee is the compile error itself.
pub(super) fn public_failure(error: &grapt_runtime::CoordinatorError) -> Failure {
    use grapt_runtime::CoordinatorError;
    match error {
        CoordinatorError::UsdBudget(budget) => match budget {
            grapt_runtime::UsdBudgetError::Exceeded { .. } => {
                Failure::UsdBudgetExceeded(budget.to_string())
            }
            grapt_runtime::UsdBudgetError::PricingUnavailable
            | grapt_runtime::UsdBudgetError::UsageUnavailable
            | grapt_runtime::UsdBudgetError::Arithmetic => {
                Failure::UsdBudgetUnverifiable(budget.to_string())
            }
        },
        CoordinatorError::ProviderCapacity { .. } => Failure::ProviderCapacity,
        CoordinatorError::ContextCapacity { .. } => Failure::ContextCapacity,
        CoordinatorError::ProviderLimit { reset, .. } => Failure::ProviderLimit { reset: *reset },
        CoordinatorError::StepBudgetExhausted {
            policy,
            spent,
            granted,
            ..
        } => Failure::StepBudgetExhausted {
            policy: policy.clone(),
            spent: *spent,
            granted: *granted,
        },
        CoordinatorError::Context {
            failure: grapt_types::ContextFailure::ContinuityUnavailable,
            continuity: Some(failure),
            ..
        } => Failure::Continuity(*failure),
        CoordinatorError::Context {
            failure: grapt_types::ContextFailure::ContextUnfittable,
            ..
        } => Failure::CompactionRecovery(grapt_session::execution::CompactionRecovery::Unfittable),
        CoordinatorError::Context {
            failure: grapt_types::ContextFailure::CompactionDidNotFit,
            trigger: Some(grapt_types::CompactionTrigger::StructuralBound),
            ..
        } => Failure::CompactionRecovery(
            grapt_session::execution::CompactionRecovery::PayloadDidNotFit,
        ),
        CoordinatorError::Context { .. } => Failure::ContextLimit,
        // The provider's own refusal, already bounded and redacted at the
        // adapter and carried here as typed text. The row quotes it instead of
        // the generic sentence, which is the ruling: show the cause by default.
        CoordinatorError::ProviderFailed { summary, .. } => {
            Failure::ProviderFailed(summary.clone())
        }
        // The remaining variants describe the coordinator's own inability to
        // serve a known request (an unknown Session, a placement or inbox read
        // that failed, a dropped owner or drain operation, closed capacity) or a run
        // whose diagnostic belongs to the internal owner. Listing them means a new variant
        // cannot be added without deciding what the reader is told.
        CoordinatorError::UnknownSession { .. }
        | CoordinatorError::Placement { .. }
        | CoordinatorError::PlacementStore { .. }
        | CoordinatorError::Inbox { .. }
        | CoordinatorError::InboxStore { .. }
        | CoordinatorError::InboxFailure { .. }
        | CoordinatorError::Run { .. }
        | CoordinatorError::RunFailure { .. }
        | CoordinatorError::OwnerAbandoned { .. }
        | CoordinatorError::DrainAbandoned { .. }
        | CoordinatorError::CapacityClosed => Failure::Generic,
    }
}

/// Fault injection for the notice-append-failure witness: the append is
/// skipped as refused. Testkit builds only.
#[cfg(feature = "loopback-provider-testkit")]
fn notice_append_faulted() -> bool {
    std::env::var_os("GRAPT_TESTKIT_FAIL_NOTICE_APPEND").is_some()
}

#[cfg(not(feature = "loopback-provider-testkit"))]
fn notice_append_faulted() -> bool {
    false
}

/// Announce a durable execution observation. Its terminal leaves the active
/// registry before it is published, so a client that sees the terminal never
/// sees the execution active after it, and one that sees it idle can already
/// read the terminal. A terminal that failed to append
/// settles nothing: its entry stays until its guard drops, so the registry
/// never claims idle ahead of a durable failure.
pub(super) fn announce(
    active: &LiveActiveExecutions,
    hub: &DogfoodEventHub,
    session: &SessionId,
    execution: &ExecutionId,
    durable: Result<Observation, ExecutionRefusal>,
) -> Result<ObservationPublication, ExecutionRefusal> {
    let observation = durable?;
    if observation.outcome.is_some() {
        active.settle(session, execution);
    }
    Ok(publish_observation(active, hub, session, observation))
}

/// Publish a durable execution observation's authoritative status and lifecycle
/// SSE frames after any terminal active-registry settlement has already run.
pub(super) fn publish_observation(
    active: &LiveActiveExecutions,
    hub: &DogfoodEventHub,
    session: &SessionId,
    observation: Observation,
) -> ObservationPublication {
    // Keep legacy terminal activity last; the revisioned detail is already
    // committed, and a failed live offer cannot swallow its lifecycle frame.
    let status_published = active.status_emitter().is_none_or(|status| {
        let result = status.publish_current(session, |snapshot| {
            active.status_presentation(session, snapshot)
        });
        if let Err(error) = &result {
            hub.invalidate_session_because(
                session,
                &format!("session {session}: status publication unavailable: {error}"),
            );
        }
        result.is_ok()
    });
    // A dropped listener cannot turn a committed observation into failure.
    match crate::session_status::lifecycle_event(observation) {
        Ok(event) => {
            if let Err(error) = hub.publish(&event) {
                hub.invalidate_session_because(
                    session,
                    &format!(
                        "session {session}: execution observation could not be published: {error}"
                    ),
                );
                return ObservationPublication::Unavailable;
            }
        }
        Err(error) => {
            hub.invalidate_session_because(
                session,
                &format!(
                    "session {session}: execution observation could not be projected: {error}"
                ),
            );
            return ObservationPublication::Unavailable;
        }
    }
    if status_published {
        ObservationPublication::Published
    } else {
        ObservationPublication::Unavailable
    }
}

/// Keep a compactor's closed cause in the existing execution failure message.
/// No raw provider detail or new durable observation path is introduced.
pub(super) fn public_failure_with_compaction(
    location: &LiveLocation,
    session: &SessionId,
    error: &grapt_runtime::CoordinatorError,
) -> Failure {
    if matches!(
        error,
        grapt_runtime::CoordinatorError::Context {
            failure: grapt_types::ContextFailure::CompactionFailed
                | grapt_types::ContextFailure::CompactionNoProgress
                | grapt_types::ContextFailure::CompactionDidNotFit
                | grapt_types::ContextFailure::ContextUnfittable,
            ..
        }
    ) {
        if let Some(cause) = location
            .continuation
            .compaction_recovery
            .take_failure(session)
        {
            return Failure::CompactionRecovery(cause.public());
        }
        if let grapt_runtime::CoordinatorError::Context {
            failure: grapt_types::ContextFailure::CompactionDidNotFit,
            trigger,
            ..
        } = error
        {
            let recovery = &location.continuation.compaction_recovery;
            let cause = if *trigger == Some(grapt_types::CompactionTrigger::StructuralBound) {
                recovery.payload_did_not_fit(session)
            } else {
                recovery.did_not_fit(session)
            };
            return Failure::CompactionRecovery(cause.public());
        }
    }
    public_failure(error)
}
