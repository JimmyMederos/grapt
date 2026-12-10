//! One owned wake settles its execution and child callbacks before releasing custody.
use super::*;

impl LiveExecutor {
    pub async fn run(
        &self,
        session: SessionId,
        principal: SealedPrincipal,
        agent: AgentId,
        startup: (
            ExecutionId,
            crate::dogfood::execution_started::Started,
            WakeCustody,
            tokio::sync::watch::Receiver<bool>,
            MessageId,
            Option<super::super::native_notice_fence::ExternalNoticeFence>,
            Option<grapt_runtime::SpendBudget>,
        ),
    ) -> Result<Option<WakeOutcome>, ExecutionRefusal> {
        let (execution, started, wake, shutdown, input, external_notice, inherited_spend) = startup;
        // A block before the acknowledgement happens before the input is
        // promoted: the prompt stays admitted and queued for the Session's
        // next turn, and the block is a not-run-yet notice, not a refused
        // prompt (the oracle keeps it pending too).
        let observed_start = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut wake_cancelled, restarting) = (wake.cancellation(), wake.restarting());
        let entered = async {
            let Some(mut wake) = wake
                .enter(&session, &started, shutdown)
                .await
                .map_err(ExecutionRefusal::run_source)?
            else {
                return Ok(None);
            };
            let gateway = self.location.access.gateway();
            if task_application::already_promoted(&gateway, &session, &input)
                .await
                .map_err(ExecutionRefusal::run_source)?
            {
                return Ok(None);
            }
            let max = crate::dogfood::wake_custody::MAX_ACTIVE_EXECUTIONS;
            let active = self
                .active
                .register(session.clone(), execution.clone(), max)
                .map_err(ExecutionRefusal::run_source)?;
            let location = self
                .location
                .resolved(&session)
                .await
                .map_err(ExecutionRefusal::run_source)?;
            let checked = self
                .location
                .preflight(&session)
                .map_err(ExecutionRefusal::run_source)?;
            let roots = self
                .discover_roots(&location, agent.as_str(), &session)
                .await?;
            let workspace = wake
                .bind_workspace(&self.wake_slots, &checked.tool_root)
                .map_err(ExecutionRefusal::run_source)?;
            let registry_key = super::super::session_config::registry_key(
                &self.location.access.gateway(),
                &session,
                checked.record.placement.directory(),
            )
            .map_err(ExecutionRefusal::Run)?;
            let mcp_location = self.mcp.hold_location(&registry_key).await.ok_or_else(|| {
                ExecutionRefusal::Run(
                    "MCP location capacity reached; this turn remains queued".to_owned(),
                )
            })?;
            let marks = (
                started.clone(),
                execution.clone(),
                Arc::clone(&observed_start),
                workspace,
                input.clone(),
                external_notice,
                inherited_spend,
            );
            let custody =
                self.principals
                    .register(session.clone(), principal, agent, roots, marks)?;
            Ok::<_, ExecutionRefusal>(Some((wake, active, custody, mcp_location)))
        };
        // Reservation cancellation also covers the acquired-but-unregistered
        // gap and asynchronous preflight, before an active signal exists.
        let entered = tokio::select! {
            biased;
            _ = wake_cancelled.wait_for(|stopped| *stopped) =>
                crate::dogfood::wake_custody::WakeReservation::cancelled_result(restarting).map(|_| None).map_err(ExecutionRefusal::run_source),
            result = entered => result,
        };
        let (_wake, _active, _principal_custody, _mcp_location) = match entered {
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
        tokio::select! {
            biased;
            result = &mut running => result,
            _ = async { drop(wake_cancelled.wait_for(|stopped| *stopped).await); } => {
                self.interrupt(&session, None).await?;
                running.await
            }
        }
    }

    /// Drain the acknowledged execution: fire the child start hook, snapshot
    /// the MCP catalog, run the wake, then settle its terminal record.
    async fn drain(&self, run: Execution<'_>) -> Result<Option<WakeOutcome>, ExecutionRefusal> {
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
                    _ = cancelled.wait_for(|interrupted| *interrupted) => Ok(Vec::new()),
                    result = hooks.fire(crate::dogfood::hooks::Event::SubagentStart, session, None) => result,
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
                _ = cancelled.wait_for(|interrupted| *interrupted) => {}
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
        self.location.compaction_recovery.take_failure(session);
        let (woke, scoped_interrupted) = match child_started {
            Ok(()) => self.wake_task(session, &mut cancelled).await,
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

    /// Record the execution's terminal, then run the advisory follow-ups that
    /// never change it: tail timing, calibration and the child stop hook.
    async fn settle(
        &self,
        run: &Execution<'_>,
        settlement: Settlement,
        child_hooks: Option<Arc<crate::dogfood::hooks::HookRuntime>>,
    ) -> Result<Option<WakeOutcome>, ExecutionRefusal> {
        let Settlement {
            result,
            was_interrupted,
            failure,
        } = settlement;
        let session = run.session;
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
        let terminal = self.observe_terminal(run, observed, &failure);
        self.report_tail_samples();
        // Advisory: the calibration write follows the terminal, never delays it.
        self.location.persist_calibration(session);
        // This observer follows settlement even when preparation or the provider failed.
        // Its failure cannot turn an already completed child into a retry.
        if let Some(hooks) = child_hooks {
            if let Err(reason) = hooks
                .fire(crate::dogfood::hooks::Event::SubagentStop, session, None)
                .await
            {
                crate::diagnostics::report(format!(
                    "session {session}: SubagentStop hook failed after settlement: {reason}"
                ));
            }
        }
        let published = matches!(
            terminal,
            Ok(observations::ObservationPublication::Published)
        );
        let outcome = result.map_err(|error| ExecutionRefusal::settled_run(error, published))?;
        terminal?;
        // Session-scoped diagnostics are consumed by their own run and never
        // promoted into provider/runtime failure after commit.
        let _advisory = self.publication.take(session);
        Ok(Some(outcome))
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

    /// Publish the terminal observation once a start was observed; a failure
    /// to record it invalidates the Session for its clients.
    fn observe_terminal(
        &self,
        run: &Execution<'_>,
        observed: grapt_session::execution::Outcome,
        failure: &grapt_session::execution::Failure,
    ) -> Result<observations::ObservationPublication, ExecutionRefusal> {
        let session = run.session;
        let _settle_span = timing::session_context(
            &self.location.timing,
            session,
            grapt_types::timing::TimingClass::Execution,
        )
        .span(grapt_types::timing::TimingStage::ExecutionSettle);
        let terminal = if run
            .observed_start
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.observe_execution(session, run.execution, Some(observed), failure)
        } else {
            Ok(observations::ObservationPublication::Unavailable)
        };
        if let Err(error) = &terminal {
            self.hub.invalidate_session_because(
                session,
                &format!("session {session}: execution terminal could not be recorded: {error}"),
            );
        }
        terminal
    }
}

/// The one execution a wake runs, borrowed by each step that drains and settles it.
#[derive(Clone, Copy)]
struct Execution<'a> {
    session: &'a SessionId,
    execution: &'a ExecutionId,
    started: &'a crate::dogfood::execution_started::Started,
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
        location: &crate::dogfood::locations::ResolvedLocation,
        agent: &str,
        session: &SessionId,
    ) -> Result<crate::dogfood::instructions::InstructionRoots, ExecutionRefusal> {
        let gateway = self.location.access.gateway();
        crate::dogfood::instructions::InstructionRoots::discover_for_session(
            location,
            &self.plugins,
            agent,
            &gateway,
            session,
        )
        .await
        .map_err(ExecutionRefusal::Run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dogfood::backend_result::ExecutionFailure;
    use crate::dogfood::execution::plugin::HookError;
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
