//! Bind journaled status observations to the registry's current execution.
use super::{ConfirmationError, LiveActiveExecutions, StatusError};
use crate::execution_types::StatusInputs;
use crate::human_input;
use grapt_session::service_state::{Action, Change, Kind, Reason, Snapshot, State};
use grapt_types::{ExecutionId, SessionId};

impl LiveActiveExecutions {
    pub(crate) fn admission_paused(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        input: &grapt_types::MessageId,
        reason: &str,
    ) {
        let Some(emitter) = self.status_emitter() else {
            return;
        };
        let result = emitter.observe_owned(
            session,
            execution,
            Change::Start,
            || {
                if self
                    .status_inputs(session, None)
                    .is_some_and(|entry| &entry.execution != execution)
                {
                    return Ok(None);
                }
                Ok(Some(State::described(
                    Kind::Paused,
                    Reason::Preparing,
                    reason,
                    Some(Action::InspectSession),
                )))
            },
            {
                let (session, input) = (session.clone(), input.clone());
                move |inbox| {
                    Ok(inbox
                        .pending_inputs(&session)?
                        .iter()
                        .any(|pending| pending.input == input))
                }
            },
            |_| {},
            |snapshot| {
                self.status_presentation(session, snapshot)
                    .map_err(StatusError::Confirmation)
            },
        );
        if let Err(error) = result {
            emitter.observation_unavailable(session, &error.to_string());
        }
    }

    pub(crate) fn observe_release(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        released: StatusInputs,
    ) {
        let Some(emitter) = self.status_emitter() else {
            return;
        };
        let result = emitter.observe_owned(session, execution, Change::Recover,
            || {
                if self.status_inputs(session, None).is_some() { return Ok(None); }
                let state = match (released.cancelled, released.shutdown) {
                    (true, shutdown) => {
                        let (reason, message) = match shutdown {
                            Some(crate::execution_types::StopReason::ServeWindowExpired) =>
                                (Reason::WindowClosed, "The serving window closed; the prompt and work so far are kept."),
                            Some(crate::execution_types::StopReason::TimeLimit) =>
                                (Reason::TimeLimit, "The execution reached its time limit; the prompt and work so far are kept."),
                            Some(crate::execution_types::StopReason::ServiceStopped | crate::execution_types::StopReason::TerminalClosed) =>
                                (Reason::Shutdown, "The service stopped this execution; the prompt and work so far are kept."),
                            None => (Reason::User, "The execution was interrupted; the prompt and work so far are kept."),
                        };
                        State::described(Kind::Interrupted, reason, message, Some(Action::FollowUp))
                    }
                    _ => State::described(Kind::Disconnected, Reason::ProcessLoss,
                        "The execution owner stopped without a terminal status; work so far is kept. Send a follow-up prompt to continue.", Some(Action::FollowUp)),
                };
                Ok(Some(state))
            }, |_| Ok(true), |_| {},
            |snapshot| self.status_presentation(session, snapshot).map_err(StatusError::Confirmation),
        );
        if let Err(error) = result {
            emitter.observation_unavailable(session, &error.to_string());
        }
    }

    /// Re-offer `session`'s current status to its viewers: a Session-scoped
    /// cue that its queue changed without a promotion, such as a withdrawal.
    /// Only that Session's frame is offered; no stream ends, so no other
    /// Session's viewer or pending approval is disturbed.
    pub(crate) fn republish_status(&self, session: &SessionId) -> Result<(), StatusError> {
        let Some(emitter) = self.status_emitter() else {
            return Ok(());
        };
        emitter.publish_current(session, |snapshot| {
            self.status_presentation(session, snapshot)
        })
    }

    pub(crate) fn validate_state(
        &self,
        session: &SessionId,
        snapshot: &Snapshot,
    ) -> Result<(), ConfirmationError> {
        confirm(self.status_inputs(session, None).as_ref(), snapshot)
    }

    pub(crate) fn status_presentation(
        &self,
        session: &SessionId,
        snapshot: &Snapshot,
    ) -> Result<crate::session_status::Presentation, ConfirmationError> {
        let inputs = self.status_inputs(session, None);
        let entry = inputs.as_ref();
        confirm(entry, snapshot)?;
        let status = if snapshot.state.active() {
            entry
                .and_then(|entry| entry.retry.clone())
                .unwrap_or_else(grapt_api::wire::SessionStatusInfo::busy)
        } else {
            grapt_api::wire::SessionStatusInfo::idle()
        };
        let phase = (snapshot.state.active() && entry.is_some_and(|entry| entry.phase.is_some()))
            .then_some(grapt_api::wire::SessionStatusPhase::Compacting);
        Ok(crate::session_status::Presentation { status, phase })
    }

    /// No registry guard survives the call into the journal; the publisher
    /// captures the current owner only after taking the journal's order.
    pub(crate) fn record_state(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        change: Change,
    ) {
        let Some(emitter) = self.status_emitter() else {
            return;
        };
        let result = emitter.observe_owned(
            session,
            execution,
            change,
            || Ok(self.current_state(session, execution)),
            |_| Ok(true),
            |available| {
                self.status_committed(session, execution, available);
            },
            |snapshot| {
                self.status_presentation(session, snapshot)
                    .map_err(StatusError::Confirmation)
            },
        );
        if let Err(error) = result {
            emitter.observation_unavailable(session, &error.to_string());
        }
    }

    fn current_state(&self, session: &SessionId, execution: &ExecutionId) -> Option<State> {
        let entry = self.status_inputs(session, Some(execution))?;
        if let Some(kind) = entry.human_input {
            return Some(match kind {
                human_input::Kind::Permission => State::described(
                    Kind::Waiting,
                    Reason::Permission,
                    "Waiting for permission; review the open approval request.",
                    Some(Action::ReviewPermission),
                ),
                human_input::Kind::Question => State::described(
                    Kind::Waiting,
                    Reason::Question,
                    "Waiting for your answer to the open question.",
                    Some(Action::AnswerQuestion),
                ),
            });
        }
        if let Some(grapt_api::wire::SessionStatusInfo::Retry { action, .. }) = &entry.retry {
            let provider_slot = action
                .as_ref()
                .is_some_and(|action| action.reason() == "provider_slot");
            return Some(if provider_slot {
                State::described(
                    Kind::Waiting,
                    Reason::ProviderSlot,
                    "Waiting for a provider slot; queued work will resume automatically.",
                    Some(Action::Wait),
                )
            } else {
                State::described(
                    Kind::Waiting,
                    Reason::ProviderRetry,
                    "The provider is retrying; work so far is kept.",
                    Some(Action::Wait),
                )
            });
        }
        if entry.phase.is_some() {
            return Some(State::described(
                Kind::Running,
                Reason::Compacting,
                "Compacting context before continuing.",
                None,
            ));
        }
        if entry.preparing {
            return Some(State::described(
                Kind::Waiting,
                Reason::Preparing,
                "Preparing this execution; the prompt is admitted.",
                Some(Action::Wait),
            ));
        }
        Some(State::plain(Kind::Running))
    }
}

fn confirm(entry: Option<&StatusInputs>, snapshot: &Snapshot) -> Result<(), ConfirmationError> {
    match entry {
        Some(entry) if snapshot.execution.as_ref() != Some(&entry.execution) => {
            Err(ConfirmationError::OwnerChanged)
        }
        Some(entry) if !entry.available => Err(ConfirmationError::CommitUnavailable),
        None if snapshot.state.active() => Err(ConfirmationError::OwnerGone),
        _ => Ok(()),
    }
}
