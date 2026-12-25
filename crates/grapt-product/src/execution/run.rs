//! One owned wake settles its execution and child callbacks before releasing custody.
use super::*;

pub(crate) struct ExecutionStartup {
    pub(crate) execution: ExecutionId,
    pub(crate) started: crate::execution_started::Started,
    pub(crate) wake: WakeCustody,
    pub(crate) wake_completion: Option<grapt_engine::wake_custody::WakeCompletion>,
    pub(crate) shutdown: tokio::sync::watch::Receiver<bool>,
    pub(crate) input: MessageId,
    pub(crate) external_notice:
        Option<crate::stateengine::native_notice_fence::ExternalNoticeFence>,
    pub(crate) inherited_spend: Option<grapt_runtime::SpendBudget>,
}

struct EnterRun<'a> {
    execution: &'a ExecutionId,
    started: &'a crate::execution_started::Started,
    wake: WakeCustody,
    wake_completion: Option<grapt_engine::wake_custody::WakeCompletion>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    input: &'a MessageId,
    external_notice: Option<crate::stateengine::native_notice_fence::ExternalNoticeFence>,
    inherited_spend: Option<grapt_runtime::SpendBudget>,
    observed_start: &'a Arc<std::sync::atomic::AtomicBool>,
}

/// RAII custody guard binding wake admission, its optional completion receipt,
/// and the active-registry guard so every exit path (normal settlement,
/// preflight failure, cancellation, or future abort) releases in strict global
/// lock order `Slot::state` (outer) -> `LiveActiveExecutions::sessions` (inner)
/// while keeping `Slot::custody` alive across SSE publication.
struct RunCustody<'a> {
    wake: Option<grapt_engine::wake_custody::WakeGuard>,
    wake_completion: Option<grapt_engine::wake_custody::WakeCompletion>,
    active: Option<crate::session_status::LiveActiveGuard<'a>>,
}

impl<'a> RunCustody<'a> {
    fn new(
        wake: grapt_engine::wake_custody::WakeGuard,
        wake_completion: Option<grapt_engine::wake_custody::WakeCompletion>,
        active: crate::session_status::LiveActiveGuard<'a>,
    ) -> Self {
        Self {
            wake: Some(wake),
            wake_completion,
            active: Some(active),
        }
    }

    fn bind_workspace(
        &mut self,
        slots: &grapt_engine::wake_custody::WakeSlots,
        root: &std::path::Path,
    ) -> Result<std::path::PathBuf, grapt_engine::wake_custody::WakeError> {
        match self.wake.as_mut() {
            Some(wake) => wake.bind_workspace(slots, root),
            None => Err(grapt_engine::wake_custody::WakeError::WorkspaceOwnerUnavailable),
        }
    }

    fn settle_active(mut self) -> (Option<grapt_engine::wake_custody::CustodyHold>, bool) {
        let completion = self.wake_completion.take();
        let active = self.active.take();
        match self.wake.take() {
            Some(wake) => {
                let (hold, owe_idle) = wake.release_admission_with(completion, || {
                    active.is_some_and(crate::session_status::LiveActiveGuard::settle_under_lock)
                });
                (Some(hold), owe_idle)
            }
            None => (
                None,
                active.is_some_and(crate::session_status::LiveActiveGuard::settle_under_lock),
            ),
        }
    }
}

impl Drop for RunCustody<'_> {
    fn drop(&mut self) {
        let completion = self.wake_completion.take();
        let active = self.active.take();
        if let Some(wake) = self.wake.take() {
            let (custody_hold, release) = wake.release_admission_with(completion, || {
                active.map(crate::session_status::LiveActiveGuard::release_under_lock)
            });
            if let Some(release) = release {
                release.finish();
            }
            drop(custody_hold);
        } else {
            drop(active);
            drop(completion);
        }
    }
}

struct EnteredRun<'a> {
    custody: RunCustody<'a>,
    principal_custody: super::principals::PromptPrincipalCustody,
    mcp_location: grapt_extensions::mcp::TurnHold,
}

struct SettledRun {
    result: Result<WakeOutcome, grapt_runtime::CoordinatorError>,
    recorded: Option<Result<grapt_session::execution::Observation, ExecutionRefusal>>,
    child_hooks: Option<Arc<crate::hooks::HookRuntime>>,
}

impl LiveExecutor {
    pub(crate) async fn run(
        &self,
        session: SessionId,
        principal: SealedPrincipal,
        agent: AgentId,
        startup: ExecutionStartup,
    ) -> Result<Option<WakeOutcome>, ExecutionRefusal> {
        let ExecutionStartup {
            execution,
            started,
            wake,
            wake_completion,
            shutdown,
            input,
            external_notice,
            inherited_spend,
        } = startup;
        // A block before the acknowledgement happens before the input is
        // promoted: the prompt stays admitted and queued for the Session's
        // next turn, and the block is a not-run-yet notice, not a refused
        // prompt (the oracle keeps it pending too).
        let observed_start = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut wake_cancelled, restarting) = (wake.cancellation(), wake.restarting());
        let entered = self.enter_run(
            &session,
            principal,
            agent,
            EnterRun {
                execution: &execution,
                started: &started,
                wake,
                wake_completion,
                shutdown,
                input: &input,
                external_notice,
                inherited_spend,
                observed_start: &observed_start,
            },
        );
        // Reservation cancellation also covers the acquired-but-unregistered
        // gap and asynchronous preflight, before an active signal exists.
        let entered = tokio::select! {
            biased;
            // Drop the watch::Ref read guard before select! drops `entered` (and its WakeCompletion -> OwnerLife::drop).
            _ = async { drop(wake_cancelled.wait_for(|stopped| *stopped).await); } =>
                grapt_engine::wake_custody::WakeReservation::cancelled_result(restarting).map(|_| None).map_err(ExecutionRefusal::run_source),
            result = entered => result,
        };
        let EnteredRun {
            custody,
            principal_custody,
            mcp_location,
        } = match entered {
            Ok(Some(held)) => held,
            Ok(None) => {
                started.settle(Ok(()));
                return Ok(None);
            }
            Err(error) => {
                return self.not_run_yet(&session, &execution, &input, &started, error.reason())
            }
        };
        // From BEFORE the acknowledgement until the drain ends, clients see
        // this Session as active, and an interrupt reaches it even before its
        // drain exists: no acknowledged caller can interrupt into a gap.
        let running = self.drain(Execution {
            session: &session,
            execution: &execution,
            started: &started,
            observed_start: &observed_start,
        });
        tokio::pin!(running);
        let settled = tokio::select! {
            biased;
            settled = &mut running => Ok(settled),
            _ = async { drop(wake_cancelled.wait_for(|stopped| *stopped).await); } => {
                match self.interrupt(&session).await {
                    Ok(_) => Ok(running.await),
                    Err(error) => Err(error),
                }
            }
        };
        drop(mcp_location);
        drop(principal_custody);
        let settled = match settled {
            Ok(settled) => settled,
            Err(error) => {
                drop(custody);
                return Err(error);
            }
        };
        let (outcome, child_hooks) = self.finish_settlement(&session, custody, settled);
        // Advisory post-settlement I/O (calibration persistence and child stop
        // hooks) runs after active status, wake custody, and terminal SSE
        // frames have settled, and outside `wake_cancelled` selection so it can
        // neither stall active status nor allow late cancellation to skip
        // terminal SSE publication.
        self.run_post_settlement(&session, child_hooks).await;
        outcome
    }

    async fn enter_run(
        &self,
        session: &SessionId,
        principal: SealedPrincipal,
        agent: AgentId,
        enter: EnterRun<'_>,
    ) -> Result<Option<EnteredRun<'_>>, ExecutionRefusal> {
        let Some(wake) = enter
            .wake
            .enter(session, || enter.started.settle(Ok(())), enter.shutdown)
            .await
            .map_err(ExecutionRefusal::run_source)?
        else {
            return Ok(None);
        };
        let gateway = self.location.access.gateway();
        let Some(floor) = task_application::unpromoted_floor(&gateway, session, enter.input)
            .await
            .map_err(ExecutionRefusal::run_source)?
        else {
            return Ok(None);
        };
        // This turn reads and extends the cached prompt itself.
        if let Some(parked) = self.active.parked_shells() {
            parked.forget(session);
        }
        let max = grapt_engine::wake_custody::MAX_ACTIVE_EXECUTIONS;
        let active = self
            .active
            .register(session.clone(), enter.execution.clone(), max)
            .map_err(ExecutionRefusal::run_source)?;
        // Read before registering: only this run promotes from here, so a
        // stop naming an input promoted above the floor names this run.
        self.active
            .bind_history_floor(session, enter.execution, floor);
        let mut custody = RunCustody::new(wake, enter.wake_completion, active);
        let location = self
            .location
            .resolved(session)
            .await
            .map_err(ExecutionRefusal::run_source)?;
        let checked = self
            .location
            .preflight(session)
            .map_err(ExecutionRefusal::run_source)?;
        let roots = self
            .discover_roots(&location, agent.as_str(), session)
            .await?;
        let workspace = custody
            .bind_workspace(&self.wake_slots, &checked.tool_root)
            .map_err(ExecutionRefusal::run_source)?;
        let registry_key = crate::application::session_config::registry_key(
            &self.mcp,
            &self.location.access.gateway(),
            session,
            checked.record.placement.directory(),
        )
        .map_err(|error| ExecutionRefusal::Run(error.to_string()))?;
        let mcp_location = self.mcp.hold_location(&registry_key, session).await;
        let mcp_location = mcp_location.ok_or_else(|| {
            ExecutionRefusal::Run(
                "MCP location capacity reached; this turn remains queued".to_owned(),
            )
        })?;
        let marks = super::principals::PromptRegistration {
            started: enter.started.clone(),
            execution: enter.execution.clone(),
            observed: Arc::clone(enter.observed_start),
            workspace,
            input: enter.input.clone(),
            external_notice: enter.external_notice,
            inherited_spend: enter.inherited_spend,
            cached_catalog: checked.providers.cached_catalog.clone(),
        };
        let principal_custody =
            self.principals
                .register(session.clone(), principal, agent, roots, marks)?;
        Ok(Some(EnteredRun {
            custody,
            principal_custody,
            mcp_location,
        }))
    }

    /// Drain the acknowledged execution: fire the child start hook, snapshot
    /// the MCP catalog, run the wake, then settle its terminal record.
    async fn drain(&self, run: Execution<'_>) -> SettledRun {
        let Execution {
            session, execution, ..
        } = run;
        let (_preparing, mut cancelled) = self.active.prepare(session.clone());
        // Everything above refuses synchronously; the prompt response waits
        // for it. It does not wait for MCP startup: each server's startup and
        // catalog phases are configurable up to a day, so no client allowance
        // could cover them truthfully. Whatever fails from here on is recorded
        // as this execution's failure (below), as for a queued admission.
        run.started.settle(Ok(()));
        let (child_hooks, child_started) = match self.child_hooks(session, execution).await {
            Ok(Some(hooks)) => {
                let started = tokio::select! {
                    biased;
                    _ = async { drop(cancelled.wait_for(|interrupted| *interrupted).await); } => Ok(Vec::new()),
                    result = hooks.fire(crate::hooks::Event::SubagentStart, session, None) => result,
                };
                let started =
                    started
                        .map(|_| ())
                        .map_err(|reason| grapt_runtime::CoordinatorError::Run {
                            session: session.as_str().into(),
                            reason: reason.to_string(),
                        });
                (Some(hooks), started)
            }
            Ok(None) => (None, Ok(())),
            Err(error) => (
                None,
                Err(grapt_runtime::CoordinatorError::run_failure(session, error)),
            ),
        };
        // Snapshot the MCP catalog BEFORE planning begins. This is the async
        // boundary; everything after it plans synchronously. An interrupt
        // stops a slow MCP startup here instead of waiting it out.
        let mut unavailable = None;
        if child_started.is_ok() {
            tokio::select! {
                biased;
                _ = async { drop(cancelled.wait_for(|interrupted| *interrupted).await); } => {}
                refreshed = self.refresh_published_tools(session) => unavailable = refreshed,
            }
        }
        // Recorded when the chain opens, after the promotion: before the
        // answer, after the message it answers. An interrupted refresh
        // found nothing to report.
        if let Some(unavailable) = unavailable {
            self.principals.hold_mcp_notice(session, unavailable);
        }
        let _snapshot = PublishedSnapshotGuard {
            snapshots: self.published.clone(),
            session: session.clone(),
        };
        self.location
            .continuation
            .compaction_recovery
            .take_failure(session);
        let (woke, scoped_interrupted) = match child_started {
            Ok(()) => self.wake_cached(session, &mut cancelled).await,
            Err(error) => (Err(error), false),
        };
        let failure = woke
            .as_ref()
            .err()
            .map_or(grapt_session::execution::Failure::Generic, |error| {
                observations::public_failure_with_compaction(&self.location, session, error)
            });
        if let Err(error) = &woke {
            self.note_context_stop(session, execution, error);
        }
        self.report_dispatch_samples();
        let was_interrupted = self.interrupted.take(session) || scoped_interrupted;
        #[cfg(feature = "handover-crash-fixture")]
        if was_interrupted {
            crate::fixture_seam::hold(crate::fixture_seam::HoldPoint::ExecutionInterrupted).await;
        }
        let settlement = Settlement {
            result: woke,
            was_interrupted,
            failure,
        };
        self.settle(&run, settlement, child_hooks).await
    }

    /// Record the execution's durable terminal and tail timing, deferring
    /// advisory post-settlement I/O (`persist_calibration`, `SubagentStop`)
    /// until after active status and terminal SSE frames have settled.
    async fn settle(
        &self,
        run: &Execution<'_>,
        settlement: Settlement,
        child_hooks: Option<Arc<crate::hooks::HookRuntime>>,
    ) -> SettledRun {
        let Settlement {
            result,
            was_interrupted,
            failure,
        } = settlement;
        if result.is_err()
            && !run
                .observed_start
                .load(std::sync::atomic::Ordering::Acquire)
        {
            self.record_failed_start(run, &failure).await;
        }
        let observed = if result.is_err() {
            grapt_session::execution::Outcome::Failed
        } else if was_interrupted {
            grapt_session::execution::Outcome::Interrupted
        } else {
            grapt_session::execution::Outcome::Succeeded
        };
        let recorded = self.record_terminal(run, observed, &failure);
        self.report_tail_samples();
        SettledRun {
            result,
            recorded,
            child_hooks,
        }
    }

    fn finish_settlement(
        &self,
        session: &SessionId,
        custody: RunCustody<'_>,
        settled: SettledRun,
    ) -> (
        Result<Option<WakeOutcome>, ExecutionRefusal>,
        Option<Arc<crate::hooks::HookRuntime>>,
    ) {
        let SettledRun {
            result,
            recorded,
            child_hooks,
        } = settled;
        // Session-scoped diagnostics are consumed by their own run before
        // releasing custody so a successor's diagnostics cannot be cleared.
        let _advisory = self.publication.take(session);
        let terminal = match recorded {
            Some(Ok(observation)) if observation.outcome.is_some() => {
                let (custody_hold, owe_idle) = custody.settle_active();
                self.active.publish_idle_if_owed(session, owe_idle);
                let publication = observations::publish_observation(
                    &self.active,
                    &self.hub,
                    session,
                    observation,
                );
                drop(custody_hold);
                Ok(publication)
            }
            Some(Ok(observation)) => {
                let publication = observations::publish_observation(
                    &self.active,
                    &self.hub,
                    session,
                    observation,
                );
                drop(custody);
                Ok(publication)
            }
            Some(Err(error)) => {
                self.hub.invalidate_session_because(
                    session,
                    &format!(
                        "session {session}: execution terminal could not be recorded: {error}"
                    ),
                );
                drop(custody);
                Err(error)
            }
            None => {
                drop(custody);
                Ok(observations::ObservationPublication::Unavailable)
            }
        };
        let published = matches!(
            terminal,
            Ok(observations::ObservationPublication::Published)
        );
        let outcome = result
            .map_err(|error| ExecutionRefusal::settled_run(error, published))
            .and_then(|outcome| terminal.map(|_| Some(outcome)));
        (outcome, child_hooks)
    }

    async fn run_post_settlement(
        &self,
        session: &SessionId,
        child_hooks: Option<Arc<crate::hooks::HookRuntime>>,
    ) {
        // Advisory: the calibration write follows terminal settlement, never
        // altering or delaying active status or SSE publication.
        self.location.persist_calibration(session);
        self.location.persist_body_limits(session);
        // This observer follows settlement even when preparation or the provider failed.
        // Its failure cannot turn an already completed child into a retry.
        if let Some(hooks) = child_hooks {
            if let Err(reason) = hooks
                .fire(crate::hooks::Event::SubagentStop, session, None)
                .await
            {
                crate::diagnostics::report(format!(
                    "session {session}: SubagentStop hook failed after settlement: {reason}"
                ));
            }
        }
    }

    async fn record_failed_start(
        &self,
        run: &Execution<'_>,
        failure: &grapt_session::execution::Failure,
    ) {
        let Execution {
            session, execution, ..
        } = *run;
        // A waiting admission may already be acknowledged. If preparing
        // its chain fails, record the execution that tried and failed;
        // this does not assert that an LLM Step or provider call existed.
        // Only the Session's writer records it: a start refused with
        // the election leaves the writer, and the record, to its owner.
        // Ownership is read from the store, and an unreadable answer
        // refuses: a cached token another owner fenced is not ownership.
        let refusal = failed_start_refusal(self.location.access.holds_writer(session).await);
        if let Some(reason) = refusal {
            self.hub.invalidate_session_because(
                session,
                &format!("session {session}: {reason}, so its failed start was not recorded here"),
            );
        } else if self
            .observe_execution(session, execution, None, failure)
            .is_ok()
        {
            run.observed_start
                .store(true, std::sync::atomic::Ordering::Release);
        } else {
            self.hub.invalidate_session_because(
                session,
                &format!("session {session}: failed execution start could not be recorded"),
            );
        }
    }

    /// Record the durable terminal observation once a start was observed.
    fn record_terminal(
        &self,
        run: &Execution<'_>,
        observed: grapt_session::execution::Outcome,
        failure: &grapt_session::execution::Failure,
    ) -> Option<Result<grapt_session::execution::Observation, ExecutionRefusal>> {
        let session = run.session;
        let _settle_span = timing::session_context(
            &self.location.timing,
            session,
            grapt_types::timing::TimingClass::Execution,
        )
        .span(grapt_types::timing::TimingStage::ExecutionSettle);
        run.observed_start
            .load(std::sync::atomic::Ordering::Acquire)
            .then(|| {
                self.record_execution_observation(session, run.execution, Some(observed), failure)
            })
    }
}

/// The one execution a wake runs, borrowed by each step that drains and settles it.
#[derive(Clone, Copy)]
struct Execution<'a> {
    session: &'a SessionId,
    execution: &'a ExecutionId,
    started: &'a crate::execution_started::Started,
    observed_start: &'a std::sync::atomic::AtomicBool,
}

/// What running the wake established, before its terminal is recorded.
struct Settlement {
    result: Result<WakeOutcome, grapt_runtime::CoordinatorError>,
    was_interrupted: bool,
    failure: grapt_session::execution::Failure,
}

/// Why a failed start may not be recorded here, given whether this instance
/// is confirmed as the Session's writer: anything short of a durable yes refuses.
pub(super) fn failed_start_refusal(
    owned: Result<bool, super::inbox_access::InboxAccessError<grapt_store::WriteError>>,
) -> Option<String> {
    match owned {
        Ok(true) => None,
        Ok(false) => Some("another writer holds this Session".to_owned()),
        Err(error) => Some(format!("its writer could not be confirmed ({error})")),
    }
}

impl LiveExecutor {
    async fn discover_roots(
        &self,
        location: &crate::locations::ResolvedLocation,
        agent: &str,
        session: &SessionId,
    ) -> Result<crate::instructions::InstructionRoots, ExecutionRefusal> {
        let gateway = self.location.access.gateway();
        crate::instructions::InstructionRoots::discover_for_session(
            location,
            &self.plugins,
            agent,
            &gateway,
            session,
        )
        .await
        .map_err(|error| ExecutionRefusal::Run(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_result::ExecutionFailure;
    use crate::execution::plugin::HookError;
    use std::error::Error;

    #[test]
    fn published_hook_failure_keeps_its_filesystem_error() -> Result<(), Box<dyn Error>> {
        let session = "ses_hook_failure".parse()?;
        let workspace = tempfile::tempdir()?;
        let missing = workspace.path().join("missing-child-workspace");
        let io = std::fs::canonicalize(missing)
            .err()
            .ok_or("fixture exists")?;
        let reason = format!("live provider execution refused: run failed for {session}: Session hook directory is unreadable: {io}");
        let error =
            grapt_runtime::CoordinatorError::run_failure(&session, HookError::Directory(io));
        let failure = ExecutionFailure::from(ExecutionRefusal::settled_run(error, true));
        assert!(matches!(failure, ExecutionFailure::Published(_)));
        let coordinator = failure
            .source()
            .and_then(Error::source)
            .ok_or("coordinator error missing")?;
        let hook = coordinator
            .source()
            .and_then(|cause| cause.downcast_ref::<HookError>())
            .ok_or("hook error missing")?;
        assert_eq!(
            hook.source()
                .and_then(|cause| cause.downcast_ref::<std::io::Error>())
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::NotFound),
        );
        assert_eq!(failure.to_string(), reason);
        Ok(())
    }
}
