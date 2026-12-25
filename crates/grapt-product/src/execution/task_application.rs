//! A subagent operation owns one task, including its Steers. Queued human
//! followups keep their own serialized wake and execution identity.
use super::*;
use crate::session_status::{ActiveExecutionError, LiveActiveExecutions};
use grapt_runtime::supervisor::BoxFuture;
use grapt_runtime::{
    Boundary, Cancellation, CoordinatorError, RunOutcome, RuntimeDrain, SessionApplication,
};

pub(super) struct OneLocation(pub(super) Arc<LiveLocation>);

impl std::fmt::Debug for OneLocation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("OneLocation(<live-provider>)")
    }
}

impl LocationServiceMap for OneLocation {
    type Runtime = LiveLocation;

    fn get(&self, _location: &LocationId) -> Result<Arc<Self::Runtime>, LocationError> {
        Ok(Arc::clone(&self.0))
    }
}

#[derive(Debug)]
pub(super) struct LiveApplication {
    pub(super) runtime: RuntimeApplication<OneLocation>,
    pub(super) principals: Arc<PromptPrincipals>,
    pub(super) active: Arc<LiveActiveExecutions>,
}

pub(super) struct TaskDrain {
    runtime: RuntimeDrain<LiveLocation>,
    task: Option<MessageId>,
    /// The input this execution was started for.
    trigger: Option<MessageId>,
    promoted: bool,
    /// Whether this execution has promoted any input.
    took_input: bool,
    external_notice: Option<crate::stateengine::native_notice_fence::ExternalNoticeFence>,
}

impl SessionApplication for LiveApplication {
    type Drain = TaskDrain;

    fn session_exists<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<bool, CoordinatorError>> {
        self.runtime.session_exists(session)
    }

    fn begin_drain<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> BoxFuture<'a, Result<Self::Drain, CoordinatorError>> {
        Box::pin(self.begin_task_drain(session))
    }

    fn continuation_owed(&self, drain: &Self::Drain) -> bool {
        self.runtime.continuation_owed(&drain.runtime)
    }

    fn next_eligible<'a>(
        &'a self,
        drain: &'a mut Self::Drain,
        boundary: Boundary,
    ) -> BoxFuture<'a, Result<Option<Promotion>, CoordinatorError>> {
        Box::pin(self.next_task_eligible(drain, boundary))
    }

    fn advance<'a>(
        &'a self,
        drain: &'a mut Self::Drain,
        cancellation: Cancellation,
    ) -> BoxFuture<'a, Result<RunOutcome, CoordinatorError>> {
        self.runtime.advance(&mut drain.runtime, cancellation)
    }
}

impl LiveApplication {
    /// A subagent's drain, and one a seat's mail wake started, ends with its
    /// own task: the mail wake only announces mail, so it never goes on to
    /// take ordinary queued work, which keeps its own wake owner.
    async fn begin_task_drain(&self, session: &SessionId) -> Result<TaskDrain, CoordinatorError> {
        let child = session.clone();
        let principal = self.principals.get(session);
        let trigger = principal.as_ref().map(|principal| principal.input.clone());
        let started_by = trigger.clone();
        let single_task = self
            .runtime
            .inbox_gateway()
            .exclusive(move |inbox| {
                let subagent =
                    grapt_session::subagent::service::child_context_on(inbox.store(), &child)
                        .map_err(|error| CoordinatorError::inbox_failure(&child, error))?
                        .is_some();
                let mail = match &started_by {
                    Some(input) => inbox
                        .is_seat_mail_wake(&child, input)
                        .map_err(|error| CoordinatorError::inbox_failure(&child, error))?,
                    None => false,
                };
                Ok::<_, CoordinatorError>(subagent || mail)
            })
            .await
            .map_err(|error| CoordinatorError::inbox_failure(session, error))??;
        let task = single_task
            .then(|| {
                trigger.clone().ok_or_else(|| CoordinatorError::Run {
                    session: session.as_str().into(),
                    reason: "subagent task has no authenticated input".into(),
                })
            })
            .transpose()?;
        Ok(TaskDrain {
            runtime: self.runtime.begin_drain(session).await?.with_spend_scope(
                principal
                    .as_ref()
                    .map(|principal| principal.spend_scope.clone()),
            ),
            task,
            trigger,
            promoted: false,
            took_input: false,
            external_notice: principal.and_then(|principal| principal.external_notice),
        })
    }

    async fn next_task_eligible(
        &self,
        drain: &mut TaskDrain,
        boundary: Boundary,
    ) -> Result<Option<Promotion>, CoordinatorError> {
        // A busy Queue has its own WakeSlots owner waiting behind this task.
        // Finish this execution before that owner can promote and run it.
        // Steers still join at every safe boundary of the original task.
        drain.runtime.ensure_usable()?;
        if drain.promoted && boundary == Boundary::Idle {
            return Ok(None);
        }
        let external_notice = drain.external_notice.clone();
        let trigger = drain.trigger.clone();
        let session = drain.runtime.session().clone();
        let (active, took_input) = (Arc::clone(&self.active), drain.took_input);
        // Only where no turn is open does a queued prompt open the next one
        // ahead of a finished command's record. An open turn reads the record.
        let opening =
            boundary == Boundary::Steer && !self.runtime.continuation_owed(&drain.runtime);
        let promotion = self
            .runtime
            .next_eligible_if(&mut drain.runtime, boundary, move |inbox| {
                let refused = |error: grapt_session::inbox::InboxError| CoordinatorError::Inbox {
                    session: session.as_str().into(),
                    reason: error.to_string(),
                };
                // A run a stop has reached takes no more input: what is
                // queued behind the stop waits for the next run instead of
                // being taken into this one and interrupted with it.
                if !active.admits_input(&session, took_input) {
                    return Ok(false);
                }
                if opening
                    && inbox
                        .queued_behind_shell_records(&session)
                        .map_err(refused)?
                {
                    return Ok(false);
                }
                // A seat's mail wake under a stop's hold takes nothing, not
                // even queued human input, which would lift the hold.
                if let Some(input) = &trigger {
                    let held = inbox
                        .seat_mail_wake_held(&session, input)
                        .map_err(refused)?;
                    if held {
                        return Ok(false);
                    }
                }
                if let Some(fence) = external_notice {
                    fence
                        .validate_within(inbox)
                        .map_err(|refusal| CoordinatorError::Run {
                            session: session.as_str().into(),
                            reason: refusal.to_string(),
                        })?;
                }
                Ok(true)
            })
            .await?;
        if promotion.is_some() {
            // Later safe boundaries belong to the drain that actually started.
            drain.external_notice = None;
            drain.took_input = true;
        }
        drain.promoted |= promotion
            .as_ref()
            .is_some_and(|promotion| drain.task.as_ref() == Some(promotion.input.message()));
        Ok(promotion)
    }
}

/// A Steer already consumed by the preceding task has no independent drain.
/// Its waiting wake cannot take ownership of a later human Queue. The same
/// holds for a seat's mail wake in any Session: it only announces mail.
#[derive(Debug, thiserror::Error)]
pub(super) enum PromotionReadError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Child(#[from] grapt_session::subagent::service::SubagentError),
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("{0}")]
    Head(#[from] grapt_store::session_event_queries::SessionQueryError),
}

/// `None` once a preceding task took `input`; otherwise the Session's event
/// head on the writer, which no promotion by the run about to start is below.
pub(super) async fn unpromoted_floor(
    gateway: &InboxGateway,
    session: &SessionId,
    input: &MessageId,
) -> Result<Option<u64>, PromotionReadError> {
    let session = session.clone();
    let input = input.clone();
    gateway
        .exclusive(move |inbox| {
            let promoted =
                if grapt_session::subagent::service::child_context_on(inbox.store(), &session)?
                    .is_none()
                {
                    inbox.seat_mail_wake_promoted(&session, &input)?
                } else {
                    inbox.promoted_cursor(&session, &input)?.is_some()
                };
            if promoted {
                return Ok(None);
            }
            let head = grapt_store::session_event_queries::bounds::head(inbox.store(), &session)?;
            Ok::<_, PromotionReadError>(Some(head.map_or(0, |seq| seq.value())))
        })
        .await?
}

impl LiveExecutor {
    /// Keep operation cancellation inside the wake that owns its task. A late
    /// signal cannot reach a successor after this wake releases its custody.
    pub(super) async fn wake_task(
        &self,
        session: &SessionId,
        cancelled: &mut tokio::sync::watch::Receiver<bool>,
    ) -> (Result<WakeOutcome, CoordinatorError>, bool) {
        let initial_interrupt = std::sync::atomic::AtomicBool::new(false);
        let wake = self.coordinator.wake_with(session.clone(), || {
            let interrupted = self.active.hand_off(session);
            initial_interrupt.store(interrupted, std::sync::atomic::Ordering::Release);
            interrupted.then(|| self.active.interruption_source(session))
        });
        tokio::pin!(wake);
        let mut stopped = false;
        let result = tokio::select! {
            biased;
            _ = async { let _ = cancelled.wait_for(|interrupted| *interrupted).await; } => {
                let source = self.active.interruption_source(session);
                match self.coordinator.interrupt_by(session, source).await {
                    Ok(outcome) => {
                        stopped = outcome == grapt_runtime::InterruptOutcome::Interrupted;
                        wake.await
                    }
                    Err(error) => Err(error),
                }
            }
            result = &mut wake => result,
        };
        (
            result,
            stopped || initial_interrupt.load(std::sync::atomic::Ordering::Acquire),
        )
    }
}

impl LiveExecutor {
    pub(crate) fn shutdown(
        &self,
        session: &SessionId,
        execution: &ExecutionId,
        reason: crate::execution_types::StopReason,
    ) -> Result<(), ExecutionRefusal> {
        self.stop_refreshing(session);
        self.active
            .cancel_for_shutdown(session, execution, reason)
            .map_err(|error| ExecutionRefusal::Run(error.to_string()))?;
        if reason == crate::execution_types::StopReason::TimeLimit {
            // Only this execution ends; the service that joins every hook at
            // its own shutdown stays up.
            self.cancel_async_hooks(session, grapt_types::InterruptionSource::TimeLimit);
        }
        Ok(())
    }
    pub(crate) fn stopped_at_time_limit(&self, session: &SessionId) -> bool {
        self.active.interruption_source(session) == grapt_types::InterruptionSource::TimeLimit
    }
    pub(crate) fn interrupt_target(
        &self,
        session: &SessionId,
        expected: Option<&ExecutionId>,
    ) -> Result<Option<ExecutionId>, ActiveExecutionError> {
        let target = self.active.cancel_target(session, expected)?;
        self.cancel_async_hooks(session, grapt_types::InterruptionSource::User);
        Ok(target)
    }

    /// The running execution that promoted the input whose promotion is `seq`.
    pub(crate) fn promoted_by(&self, session: &SessionId, seq: u64) -> Option<ExecutionId> {
        self.active.promoted_by(session, seq)
    }

    /// Re-offer `session`'s current status so its viewers re-read a queue
    /// that changed without a promotion.
    pub(crate) fn queue_changed(
        &self,
        session: &SessionId,
    ) -> Result<(), crate::session_status::StatusError> {
        self.active.republish_status(session)
    }

    #[cfg(test)]
    pub(crate) fn active_registry(&self) -> &crate::session_status::LiveActiveExecutions {
        &self.active
    }

    /// An interrupted turn's background hooks stop with it, and nothing more
    /// is spent on its prompt.
    fn cancel_async_hooks(&self, session: &SessionId, by: grapt_types::InterruptionSource) {
        self.stop_refreshing(session);
        self.location
            .tools
            .session_ends
            .async_hooks()
            .cancel_session(session, by);
    }

    /// Interrupt whatever `session` is running. An interrupt aimed at one
    /// execution goes through [`Self::interrupt_target`], which refuses a
    /// stale target before it touches the Session's hooks.
    pub async fn interrupt(
        &self,
        session: &SessionId,
    ) -> Result<grapt_runtime::InterruptOutcome, ExecutionRefusal> {
        self.cancel_async_hooks(session, grapt_types::InterruptionSource::User);
        let outcome = self.interrupted.observe(session, || {
            // A preparing Session has no drain yet; its signal carries the
            // interrupt into the drain it starts. Once that drain exists the
            // coordinator interrupts it directly. All of it is local and
            // signalled at once, never behind a store read.
            self.active.cancel_for_user(session);
            let preparing = self.active.cancel_preparing(session);
            let draining = self
                .coordinator
                .interrupt_active(session, self.active.interruption_source(session));
            // A wake reserved but not yet registered is stopped here too, so
            // it cannot pass the cancellation cut while the store is read.
            self.wake_slots.cancel_waiters(session);
            Ok(if preparing || draining {
                grapt_runtime::InterruptOutcome::Interrupted
            } else {
                grapt_runtime::InterruptOutcome::NoOpIdle
            })
        })?;
        if outcome == grapt_runtime::InterruptOutcome::NoOpIdle {
            // Nothing local was running, so only the store can tell an idle
            // Session from one that does not exist. Read after the critical
            // section: no guard waits on it.
            self.coordinator
                .require_known(session)
                .await
                .map_err(|error| ExecutionRefusal::Run(error.to_string()))?;
        }
        Ok(outcome)
    }
}
