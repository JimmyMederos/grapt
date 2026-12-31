//! Esc stops the current owner before already-admitted human input can restart.
use std::path::Path;

use grapt_api::wire::{
    ApplicationFuture, InterruptRequestDto, NoContent, SessionLookupApplicationError, WireId,
};
use grapt_api::SealedPrincipal;
use grapt_session::inbox::Withdrawal;
use grapt_types::{ClockAuthority, SessionId};
use serde_json::Value;

use crate::application::{read_projection, ServerApplication};
use crate::wire_dto::{invalid, not_found, ready};
use grapt_engine::wake_custody;

#[cfg(test)]
#[path = "interrupt_pending_tests.rs"]
mod tests;

/// Whether a stop aimed at one run was refused only because that run is no
/// longer the Session's active one: it ended, or a stop already in flight
/// is for its successor. Every other refusal is a real failure.
fn target_ended(refusal: &wake_custody::StopAdmissionError<StopRequestError>) -> bool {
    matches!(
        refusal,
        wake_custody::StopAdmissionError::Interrupt(StopRequestError::Interrupt(
            crate::session_status::ActiveExecutionError::OwnerMissingOrChanged
        )) | wake_custody::StopAdmissionError::Custody(wake_custody::WakeError::ExecutionChanged)
    )
}

/// What a stop naming one input decided on the inbox writer.
enum InputStop {
    /// The input was not running: withdrawn now or before, barred, unknown,
    /// or answered before a later user input joined its run.
    Settled(Withdrawal),
    /// The run that took the input has ended.
    Ended,
    /// The stop of the run that took it, admitted.
    Admitted(ApplicationFuture<NoContent, SessionLookupApplicationError>),
    /// The stop could not be admitted.
    Refused(wake_custody::StopAdmissionError<StopRequestError>),
}

#[derive(Debug, thiserror::Error)]
enum StopRequestError {
    #[error("{0}")]
    Admission(#[from] super::prompt_mailbox::PromptAdmissionError),
    #[error("{0}")]
    Interrupt(#[source] crate::session_status::ActiveExecutionError),
}

impl ServerApplication {
    /// What any stop owes after an execution has been interrupted.
    ///
    /// An interrupted execution is not a stopped Session. A native mail signal
    /// that arrives next would find no live waiter to cancel and start the turn
    /// again, so a stop is only complete once the durable hold records that
    /// later wakes wait for an explicit resume. Cancelling the waiters drops the
    /// reservations already made; the hold is what keeps a later signal from
    /// promoting at all.
    ///
    /// Every stop goes through here — the explicit interrupt and the close
    /// grace that follows a window leaving — so neither path can keep the other's
    /// line. Only a user's explicit resume clears the hold.
    ///
    /// The waiters are cancelled again once the hold has committed: a wake
    /// admitted while it was being written cannot outlive the stop either.
    pub(crate) fn hold_after_stop(
        &self,
        session: &SessionId,
    ) -> Result<(), wake_custody::WakeHoldError> {
        self.coordination.wake_slots.cancel_waiters(session);
        let held = self
            .ensure_session_writer(session)
            .map_err(|error| wake_custody::WakeHoldError::Writer(Box::new(error)))
            .and_then(|()| {
                let (owner, created_ms) = (session.clone(), self.clock.now().as_millis());
                // A stop records its hold on the writer, never behind WAL readers.
                read_projection::blocking(|| {
                    self.inbox_gateway().exclusive_blocking(move |inbox| {
                        inbox.hold_native_mail_wakes(&owner, created_ms)
                    })
                })
                .map_err(wake_custody::WakeHoldError::Gateway)?
                .map(|_| ())
                .map_err(wake_custody::WakeHoldError::Persist)
            });
        self.coordination.wake_slots.cancel_waiters(session);
        held
    }

    /// The stop's hold, run on the calling task off the async worker: a
    /// shutdown that aborts and joins that task cannot outlive the write, so
    /// the fence the task owns is never released before the hold commits.
    pub(crate) fn hold_on_this_task(
        &self,
        session: &SessionId,
    ) -> Result<(), wake_custody::WakeHoldError> {
        read_projection::blocking(|| self.hold_after_stop(session))
    }

    /// Hold `session` again if an answer that came while it was being stopped
    /// lifted the stop's hold. Its questions are withdrawn and the stop still
    /// fences admission, so none can lift this one.
    fn hold_again_after_answer(
        &self,
        session: &SessionId,
    ) -> Result<(), wake_custody::WakeHoldError> {
        let (owner, created_ms) = (session.clone(), self.clock.now().as_millis());
        read_projection::blocking(|| {
            self.inbox_gateway()
                .exclusive_blocking(move |inbox| inbox.hold_again_after_answer(&owner, created_ms))
        })
        .map_err(wake_custody::WakeHoldError::Gateway)?
        .map(|_| ())
        .map_err(wake_custody::WakeHoldError::Persist)
    }

    /// The complete stop the last window's close owes its Session.
    ///
    /// `ExecutionBackend::close` stops what is running and drops the waiters
    /// that already exist. That alone does not keep the turn stopped: a native
    /// mail signal arriving afterwards finds nothing to cancel, promotes, and
    /// starts the turn again with no window present. So the close also records
    /// the same durable hold an explicit stop does, and only a user's explicit
    /// resume clears it.
    pub(crate) async fn close_after_last_window(&self, session: &SessionId) {
        // Recorded before the interrupt so no wake can slip between the two:
        // one arriving after the hold sees it, and one already running is
        // stopped by the close. A hold that could not be recorded is reported
        // rather than dropped: the turn is still stopped, but the next mail
        // signal may start it again.
        if let Err(error) = self.hold_after_stop(session) {
            grapt_extensions::server_log::warn(format_args!(
                "close grace warning reason=native-wake-hold-unrecorded detail={error}"
            ));
        }
        // A stop that cannot address an execution has still ended the window's
        // claim; the Session stays resumable either way, and the hold is what a
        // later wake must respect.
        if let Err(error) = self.executor.close(session).await {
            grapt_extensions::server_log::warn(format_args!(
                "close grace warning reason=interrupt-unaddressed detail={error}"
            ));
        }
        self.stop_background_shells(session).await;
        self.end_unwatched_servers(session).await;
    }

    /// End the MCP servers a client registered for this Session, unless a
    /// window came back meanwhile. They act in that client's name, so they
    /// leave with it even where the Session itself runs on without a window.
    pub(crate) async fn end_unwatched_servers(&self, session: &SessionId) {
        let windows = self.hub.windows();
        self.mcp
            .end_runtime_servers(session, || !windows.has_window(session))
            .await;
    }

    pub(crate) fn interrupt_with_pending(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: InterruptRequestDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        let session = session_id.into_inner();
        let app = self.clone();
        // The record read is blocking work: it runs off the async worker.
        Box::pin(async move {
            let (reader, target) = (app.clone(), session.clone());
            let known = tokio::task::spawn_blocking(move || reader.get_record(&target).is_ok())
                .await
                .map_err(|error| SessionLookupApplicationError::InvalidRequest(invalid(error)))?;
            if !known {
                return Err(SessionLookupApplicationError::SessionNotFound(not_found(
                    &session,
                )));
            }
            match request.input_id().as_present() {
                Some(input) => {
                    let input = input.as_inner().clone();
                    app.stop_input(principal, session, request, input).await
                }
                None => app.stop_known(principal, session, request).await,
            }
        })
    }

    /// A stop scoped to one input stops only that input's own work. Still
    /// queued, the input is withdrawn and nothing else stops. Promoted, only
    /// the run that promoted it stops. Withdrawn already, unknown, another
    /// Session's, taken by a run that has ended, or followed into its run by
    /// a later user input, it names no run of its own, so the stop changes
    /// nothing: a delayed or repeated stop never reaches the turn another
    /// client started since, even within the run they share.
    ///
    /// Whose the run is and the stop of it are decided in one job on the
    /// inbox writer, where every promotion commits: no later input can join
    /// the run between the two and have its turn stopped by this one.
    async fn stop_input(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        request: InterruptRequestDto,
        input: grapt_types::MessageId,
    ) -> Result<NoContent, SessionLookupApplicationError> {
        let refused =
            |reason: String| SessionLookupApplicationError::InvalidRequest(invalid(reason));
        read_projection::blocking(|| self.ensure_session_writer(&session))
            .map_err(|error| refused(error.to_string()))?;
        let (app, owner, created_ms) =
            (self.clone(), session.clone(), self.clock.now().as_millis());
        let decided = read_projection::on_inbox_writer(&self.inbox_gateway(), move |inbox| {
            Ok(inbox
                .withdraw_pending_user(&owner, &input, created_ms)
                .map(|withdrawal| match withdrawal {
                    Withdrawal::Promoted { seq } => {
                        #[cfg(test)]
                        tests::decided(&owner);
                        app.stop_promoted(principal, owner, request, seq)
                    }
                    settled => InputStop::Settled(settled),
                }))
        })
        .await
        .map_err(refused)?
        .map_err(|error| refused(error.to_string()))?;
        match decided {
            InputStop::Settled(Withdrawal::Withdrawn) => {
                // Other windows of this Session still list the input as
                // queued. Only they are cued to re-read their queue: no
                // stream ends, so no other Session's approval is lost.
                if let Err(error) = self.executor.queue_changed(&session) {
                    grapt_extensions::server_log::warn(format_args!(
                        "withdrawal notice unpublished session={session} detail={error}"
                    ));
                }
                Ok(NoContent)
            }
            // Barred before admission, withdrawn already, another Session's,
            // answered before a later user input joined its run, or taken by
            // a run that has ended: nothing running here is this input's.
            InputStop::Settled(_) | InputStop::Ended => Ok(NoContent),
            // Every settlement, cleanup and pending-resume failure is the
            // stop's own and is reported.
            InputStop::Admitted(stopping) => stopping.await,
            InputStop::Refused(refusal) => Err(refused(refusal.to_string())),
        }
    }

    /// Admit the stop of the run that promoted an input at `seq`, on the
    /// inbox writer: the run still answers that input, since no promotion
    /// can commit while this runs.
    fn stop_promoted(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        request: InterruptRequestDto,
        seq: u64,
    ) -> InputStop {
        let Some(execution) = self.executor.promoted_by(&session, seq) else {
            return InputStop::Ended;
        };
        match self.reserve_known_stop(principal, session.clone(), request, Some(&execution)) {
            Ok(stopping) => InputStop::Admitted(stopping),
            // Only the run having ended between the lookup and the stop's
            // admission is no failure: there is nothing left to stop.
            Err(refusal)
                if target_ended(&refusal)
                    && self.executor.promoted_by(&session, seq).as_ref() != Some(&execution) =>
            {
                InputStop::Ended
            }
            Err(refusal) => InputStop::Refused(refusal),
        }
    }

    #[cfg(test)]
    pub(crate) fn hold_after_stop_for_test(&self, session: &SessionId) -> Result<(), String> {
        self.hold_after_stop(session)
            .map_err(|error| error.to_string())
    }
    /// Stop what `session` runs: the request's own execution, if any.
    fn stop_known(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        request: InterruptRequestDto,
    ) -> ApplicationFuture<NoContent, SessionLookupApplicationError> {
        match self.reserve_known_stop(principal, session, request, None) {
            Ok(stopping) => stopping,
            Err(reason) => ready(Err(SessionLookupApplicationError::InvalidRequest(invalid(
                reason,
            )))),
        }
    }

    /// Admit a stop of what `session` runs: `target`, when a stop scoped to
    /// one input found the run that took it, else the request's own
    /// execution, if any. A refusal to admit it is returned typed, so a
    /// caller can tell a target that already ended from a real failure.
    fn reserve_known_stop(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        request: InterruptRequestDto,
        target: Option<&grapt_types::ExecutionId>,
    ) -> Result<
        ApplicationFuture<NoContent, SessionLookupApplicationError>,
        wake_custody::StopAdmissionError<StopRequestError>,
    > {
        let stop_processes = request
            .stop_processes()
            .as_present()
            .copied()
            .unwrap_or(false);
        let resume = request
            .resume_pending()
            .as_present()
            .copied()
            .unwrap_or(false);
        let execution = target.or_else(|| {
            request
                .execution_id()
                .as_value()
                .map(|wire| wire.as_inner())
        });
        // Repeated callers share the service-owned receipt without taking
        // another control slot or signalling the execution a second time.
        let (fence, control) = match self.coordination.wake_slots.reserve_stop(
            &session,
            stop_processes,
            resume,
            execution,
            || {
                // Secure cleanup custody before cancellation becomes visible.
                let control = self.coordination.prompt_mailbox.reserve_control()?;
                let target = self
                    .executor
                    .interrupt(&session, execution)
                    .map_err(StopRequestError::Interrupt)?;
                Ok::<_, StopRequestError>((target, control))
            },
        ) {
            Ok(wake_custody::StopAdmission::Owner(fence, control)) => (fence, control),
            Ok(wake_custody::StopAdmission::Joined(receipt)) => {
                return Ok(Box::pin(async move {
                    receipt.wait().await.map_err(|reason| {
                        SessionLookupApplicationError::InvalidRequest(invalid(reason))
                    })?;
                    Ok(NoContent)
                }));
            }
            Err(reason) => return Err(reason),
        };
        // No command of the stopped Session wakes it, from here on.
        self.coordination.parked_shells.abandon(&session);
        if stop_processes {
            self.executor.cancel_processes(&session);
        }
        let app = self.clone();
        let response = fence.receipt();
        // The driver, not the HTTP request, owns the fence and all cleanup waits.
        control.submit_control(Box::pin(async move {
            app.settle_stop(principal, session, fence).await;
        }));
        Ok(Box::pin(async move {
            response
                .wait()
                .await
                .map(|()| NoContent)
                .map_err(|reason| SessionLookupApplicationError::InvalidRequest(invalid(reason)))
        }))
    }

    async fn settle_stop(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        mut fence: wake_custody::StopReservation,
    ) {
        // The fence still holds admission, so no wake slips in first. The hold
        // comes after the withdrawal: an answer that won lifts an earlier hold.
        let mut failures = Vec::new();
        if let Err(reason) = self.withdraw_questions(&session) {
            failures.push(wake_custody::StopFailure::Questions(reason));
        }
        let held = self.hold_on_this_task(&session);
        let permit = match fence.drained().await {
            Ok(permit) => Some(permit),
            Err(error) => {
                failures.push(wake_custody::StopFailure::Custody(error));
                None
            }
        };
        if let Err(reason) = held {
            failures.push(wake_custody::StopFailure::Hold(reason));
        }
        if self
            .executor
            .active_executions()
            .iter()
            .any(|(active, _)| active == &session)
        {
            failures.push(wake_custody::StopFailure::ExecutionStillRunning);
        }
        // A call the stop cut short may have asked meanwhile, and its user
        // answered it before this: the stop they made still stands.
        if let Err(reason) = self.withdraw_questions(&session) {
            failures.push(wake_custody::StopFailure::Questions(reason));
        }
        if let Err(reason) = self.hold_again_after_answer(&session) {
            failures.push(wake_custody::StopFailure::Hold(reason));
        }
        // Commands left running answer to the Session, whose turn may be long
        // over: any stop ends them too.
        self.coordination.parked_shells.abandon(&session);
        if let Err(reason) = self.executor.stop_background_shells(&session).await {
            failures.push(wake_custody::StopFailure::Processes(Box::new(reason)));
        }
        drop(permit);
        let mut processes_stopped = false;
        let wake = loop {
            if fence.processes_requested() && !processes_stopped {
                self.executor.cancel_processes(&session);
                if let Err(reason) = self.executor.stop_terminals(&session).await {
                    failures.push(wake_custody::StopFailure::Processes(Box::new(reason)));
                }
                processes_stopped = true;
            }
            // The locked boundary includes a late cleanup or resume join
            // or makes a subsequent stop target newly admitted work.
            match fence
                .release_admission(processes_stopped, failures.is_empty().then_some(&session))
            {
                Ok(wake_custody::StopRelease::ProcessesRequested) => continue,
                Ok(wake_custody::StopRelease::Released(wake)) => break wake,
                Err(reason) => {
                    failures.push(wake_custody::StopFailure::Custody(reason));
                    break None;
                }
            }
        };
        let result = if let Some(error) = wake_custody::StopIncomplete::from_failures(failures) {
            Err(wake_custody::StopReceiptError::Incomplete(error))
        } else if let Some(wake) = wake {
            self.resume_interrupted_pending(principal, session, wake)
                .await
        } else {
            Ok(())
        };
        // A disconnected client does not cancel the service-owned stop.
        fence.finish(result);
    }

    async fn resume_interrupted_pending(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        wake: wake_custody::WakeReservation,
    ) -> Result<(), wake_custody::StopReceiptError> {
        use wake_custody::StopReceiptError;

        let record = self
            .get_record(&session)
            .map_err(|error| StopReceiptError::ResumePending(error.to_string()))?;
        let owner = session.clone();
        // Resume after a stop reads on the writer, never behind WAL readers.
        let pending = read_projection::on_inbox_writer(&self.inbox_gateway(), move |inbox| {
            Ok(inbox.pending_inputs(&owner))
        })
        .await
        .map_err(StopReceiptError::ResumePending)?
        .map_err(StopReceiptError::PendingRead)?
        .into_iter()
        .find(|row| {
            row.kind == grapt_session::inbox::PromotedInputKind::User
                && row
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("origin"))
                    .and_then(Value::as_str)
                    != Some("seat-startup")
        });
        let Some(pending) = pending else {
            return Ok(());
        };
        let agent = grapt_types::AgentId::new(record.agent.unwrap_or_else(|| "default".into()))
            .ok_or_else(|| {
                StopReceiptError::ResumePending("session agent identity is invalid".into())
            })?;
        #[derive(Debug, thiserror::Error)]
        enum ResumeScheduleError {
            #[error("{0}")]
            Reserve(#[from] crate::prompt_mailbox::PromptAdmissionError),
            #[error("{0}")]
            Wake(#[from] grapt_engine::wake_custody::WakeError),
            #[error("{0}")]
            Schedule(#[from] crate::prompt_submission::ScheduleAdmittedError),
        }
        let resumed = (|| -> Result<_, ResumeScheduleError> {
            let reservation = self.coordination.prompt_mailbox.reserve()?;
            let wake = self
                .coordination
                .wake_slots
                .bind_reservation(wake, Path::new(record.placement.directory()))?
                .after_interrupt();
            Ok(crate::prompt_submission::schedule_admitted(
                self,
                principal,
                crate::prompt_submission::AdmittedExecution::waking(
                    session,
                    pending.input,
                    pending.seq,
                    agent,
                    reservation,
                    wake,
                ),
            )?)
        })()
        .map_err(|reason| {
            StopReceiptError::ResumePending(format!(
                "Session stopped; the message remains queued: {reason}"
            ))
        })?;
        resumed
            .await
            .map_err(|_| {
                StopReceiptError::ResumePending(
                    "execution owner closed; the message remains queued".into(),
                )
            })?
            .map_err(|error| StopReceiptError::ResumePending(error.to_string()))?
            .map_or(Ok(()), |reason| {
                Err(StopReceiptError::ResumePending(reason))
            })
    }
}
