// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: bounded native wake custody and immutable run bindings.
//! Followup uses the existing bounded prompt driver and Session wake custody.
use std::path::Path;
use std::sync::Arc;

use grapt_api::SealedPrincipal;
use grapt_session::subagent::{
    service as subagent_service, AgentMessageRequest, FollowupCancelReason, FollowupDecision,
    FollowupReceipt, FollowupStart, FollowupState, SubagentAdmission, SubagentMode,
};
use grapt_types::{
    ClockAuthority, EffectiveGraphId, EventId, ExecutionId, IdAuthority, MessageId, OperationId,
    SessionId, SubagentOperationId, ToolCallId,
};
use serde_json::{json, Value};
use tokio::sync::watch;

use super::execution_port::ExecutionRequest;
use super::{background_child, input_events, subagent, wake_custody, ServerApplication};

#[derive(Debug, thiserror::Error)]
pub(super) enum FollowupError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Store(#[from] subagent_service::SubagentError),
    #[error("{0}")]
    SessionRead(#[from] super::read_projection::WriterSessionRecordError),
    #[error("{0}")]
    PromptAdmission(#[from] super::prompt_driver::PromptAdmissionError),
    #[error("{0}")]
    Wake(#[from] wake_custody::WakeError),
    #[error("{0}")]
    Writer(#[from] super::writer_refusal::WriterRefusal),
    #[error("{0}")]
    Settlement(#[from] super::execution_types::SpawnSettlementWriteError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("input identity: {0}")]
    InvalidInput(#[source] grapt_types::IdError),
    #[error("event identity was invalid")]
    InvalidEvent(#[source] grapt_types::IdError),
    #[error("execution identity was invalid")]
    InvalidExecutionId,
    #[error("{0}")]
    ModelTarget(String),
    #[error("followup activity owner closed")]
    ActivityClosed(#[source] watch::error::RecvError),
    #[error("operation identity")]
    OperationId,
    #[error("subagent identity")]
    SubagentId,
    #[error("graph identity")]
    GraphId,
    #[error("followup cannot target the root agent")]
    RootTarget,
    #[error("owned followup has no durable intent")]
    MissingIntent,
    #[error("followup lost its exact run binding")]
    RunBindingMismatch,
    #[error("child agent identity")]
    ChildAgentId,
    #[error("followup target is no longer a child")]
    ChildTargetChanged,
    #[error("owned followup disappeared")]
    FollowupDisappeared,
}

struct RunIds {
    operation: OperationId,
    subagent: SubagentOperationId,
    graph: EffectiveGraphId,
    input: MessageId,
    input_event: EventId,
    execution: ExecutionId,
}

impl RunIds {
    fn mint(app: &ServerApplication) -> Result<Self, FollowupError> {
        Ok(Self {
            operation: OperationId::new(format!("opr_{}", app.ids.mint().as_str()))
                .ok_or(FollowupError::OperationId)?,
            subagent: SubagentOperationId::new(format!("sub_{}", app.ids.mint().as_str()))
                .ok_or(FollowupError::SubagentId)?,
            graph: EffectiveGraphId::new(format!("efg_{}", app.ids.mint().as_str()))
                .ok_or(FollowupError::GraphId)?,
            input: format!("msg_{}", app.ids.mint().as_str())
                .parse()
                .map_err(FollowupError::InvalidInput)?,
            input_event: app
                .mint_event_checked()
                .map_err(FollowupError::InvalidEvent)?,
            execution: app
                .mint_execution_id()
                .ok_or(FollowupError::InvalidExecutionId)?,
        })
    }
}

pub(super) fn receipt_json(receipt: &FollowupReceipt) -> Value {
    let (status, operation, reason) = match &receipt.state {
        FollowupState::Queued => ("queued", None, None),
        FollowupState::Started(operation) => ("started", Some(operation.as_str()), None),
        FollowupState::Consumed => ("delivered", None, None),
        FollowupState::Cancelled(reason) => ("cancelled", None, Some(reason.as_str())),
    };
    json!({"message_id":receipt.message.as_str(),"status":status,
        "operation_id":operation,"reason":reason})
}

fn response(child: &SessionId, receipt: &FollowupReceipt) -> Result<Vec<u8>, FollowupError> {
    let mut value = receipt_json(receipt);
    value["agent_id"] = json!(child.as_str());
    Ok(serde_json::to_vec(&value)?)
}

/// One followup custody step on the writer: these reads and writes decide a
/// run, so none waits on a pooled reader, and none holds an inbox lock.
fn on_writer<R: Send + 'static>(
    app: &ServerApplication,
    work: impl FnOnce(&mut grapt_session::inbox::LentInbox<'_>) -> Result<R, FollowupError>
        + Send
        + 'static,
) -> Result<R, FollowupError> {
    let gateway = app.inbox_gateway();
    super::read_projection::blocking(|| gateway.exclusive_blocking(work))
        .map_err(FollowupError::Gateway)?
}

/// Why a followup was not delivered: refused with nothing queued, or queued
/// perhaps, with no wake this process can confirm it owns.
pub(super) enum SubmitFailure {
    Refused(String),
    Unconfirmed(String),
}

impl From<&str> for SubmitFailure {
    fn from(detail: &str) -> Self {
        Self::Refused(detail.to_owned())
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum SubmissionError {
    #[error("{0}")]
    Refused(#[from] FollowupError),
    #[error("{0}")]
    Unconfirmed(#[from] UnconfirmedFollowup),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum UnconfirmedFollowup {
    #[error("the followup may be queued ({write}); reading it back failed: {read}")]
    QueueReadBack {
        write: grapt_store::gateway::GatewayError,
        #[source]
        read: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("the followup is queued; reading whether it still needs a wake failed: {0}")]
    WakeRead(#[source] FollowupError),
    #[error("the followup is queued; its wake could not start: {0}")]
    WakeAdmission(#[source] FollowupError),
}

/// Queue `message`. A write whose answer was lost is read back on the
/// writer: a followup still queued may need this call's wake, which only
/// [`take_wake`] grants.
pub(super) fn queue(
    app: &ServerApplication,
    message: &Arc<OwnedMessage>,
) -> Result<FollowupReceipt, SubmissionError> {
    let generation = app.runtime_generation;
    let queued = {
        let (gateway, message) = (app.inbox_gateway(), Arc::clone(message));
        super::read_projection::blocking(|| {
            gateway.exclusive_blocking(move |inbox| {
                subagent_service::queue_followup_on(
                    inbox.store_mut(),
                    &message.request(),
                    generation,
                )
            })
        })
    };
    let lost = match queued {
        Ok(answer) => return answer.map_err(|error| FollowupError::Store(error).into()),
        Err(error) if error.nothing_committed() => return Err(FollowupError::Gateway(error).into()),
        Err(error) => error,
    };
    let message = Arc::clone(message);
    match on_writer(app, move |inbox| {
        subagent_service::existing_followup_on(inbox.store(), &message.request())
            .map_err(FollowupError::Store)
    }) {
        Ok(Some(receipt)) => Ok(receipt),
        Ok(None) => Err(FollowupError::Gateway(lost).into()),
        Err(error) => Err(UnconfirmedFollowup::QueueReadBack {
            write: lost,
            read: Box::new(error),
        }
        .into()),
    }
}

/// The wake a queued followup gets, unless another call's wake already
/// holds it: every caller holding a queued receipt, whether it queued the
/// row, read it back or found it, may be the one to wake it, and only one
/// may. A receipt can be stale by the time its claim is free, so the claim
/// stands only while the followup is still durably queued.
pub(super) fn take_wake(
    app: &ServerApplication,
    receipt: &FollowupReceipt,
) -> Result<Option<super::wake_custody::FollowupWakeClaim>, SubmissionError> {
    if receipt.state != FollowupState::Queued {
        return Ok(None);
    }
    let Some(claim) = app.wake_slots.claim_followup(&receipt.message) else {
        return Ok(None);
    };
    let message = receipt.message.clone();
    let current = on_writer(app, move |inbox| {
        subagent_service::followup_on(inbox.store(), &message).map_err(FollowupError::Store)
    })
    .map_err(UnconfirmedFollowup::WakeRead)?;
    Ok(current
        .is_some_and(|followup| followup.state == FollowupState::Queued)
        .then_some(claim))
}

/// An owned agent message, so a writer job can carry it.
pub(super) struct OwnedMessage {
    pub(super) sender: SessionId,
    pub(super) target: SessionId,
    pub(super) call: ToolCallId,
    pub(super) text: String,
    pub(super) created_ms: i64,
}

impl OwnedMessage {
    fn request(&self) -> AgentMessageRequest<'_> {
        AgentMessageRequest {
            sender: &self.sender,
            target: &self.target,
            call: &self.call,
            text: &self.text,
            created_ms: self.created_ms,
        }
    }
}

/// What a followup's wake needs before it can be submitted.
struct Admission {
    receipt: FollowupReceipt,
    claim: Option<wake_custody::FollowupWakeClaim>,
    reservation: super::prompt_driver::Reservation,
    wake: wake_custody::WakeReservation,
    ids: RunIds,
}

/// Reserve a wake for `child`, then queue `message`, or keep the claim a
/// retry already took on the followup it left queued.
fn admit(
    app: &ServerApplication,
    child: &SessionId,
    message: &Arc<OwnedMessage>,
    retried: Option<(FollowupReceipt, wake_custody::FollowupWakeClaim)>,
) -> Result<Admission, SubmissionError> {
    let prepared = (|| {
        let record = app.session_record_on_writer(child)?;
        let reservation = app.prompt_mailbox.reserve()?;
        let wake = app
            .wake_slots
            .reserve_for_workspace(child, Path::new(record.placement.directory()))?;
        let ids = RunIds::mint(app)?;
        app.ensure_session_writer(child)?;
        Ok::<_, FollowupError>((reservation, wake, ids))
    })();
    let ((receipt, claim), (reservation, wake, ids)) = match (retried, prepared) {
        (Some((receipt, claim)), Ok(prepared)) => ((receipt, Some(claim)), prepared),
        (Some(_), Err(error)) => return Err(UnconfirmedFollowup::WakeAdmission(error).into()),
        (None, prepared) => {
            let prepared = prepared?;
            let receipt = queue(app, message)?;
            let claim = take_wake(app, &receipt)?;
            ((receipt, claim), prepared)
        }
    };
    Ok(Admission {
        receipt,
        claim,
        reservation,
        wake,
        ids,
    })
}

pub(super) fn submit(
    app: &Arc<ServerApplication>,
    sender: &SessionId,
    child: &SessionId,
    principal: &SealedPrincipal,
    call: &ToolCallId,
    text: &str,
) -> Result<Vec<u8>, SubmitFailure> {
    submit_checked(app, sender, child, principal, call, text).map_err(|error| match error {
        SubmissionError::Refused(cause) => SubmitFailure::Refused(cause.to_string()),
        SubmissionError::Unconfirmed(cause) => SubmitFailure::Unconfirmed(cause.to_string()),
    })
}

fn submit_checked(
    app: &Arc<ServerApplication>,
    sender: &SessionId,
    child: &SessionId,
    principal: &SealedPrincipal,
    call: &ToolCallId,
    text: &str,
) -> Result<Vec<u8>, SubmissionError> {
    let message = Arc::new(OwnedMessage {
        sender: sender.clone(),
        target: child.clone(),
        call: call.clone(),
        text: text.to_owned(),
        created_ms: app.clock.now().as_millis(),
    });
    let existing = {
        let message = Arc::clone(&message);
        on_writer(app, move |inbox| {
            let store = inbox.store();
            subagent_service::authorize_message_on(store, &message.sender, &message.target)?;
            subagent_service::child_context_on(store, &message.target)?
                .ok_or(FollowupError::RootTarget)?;
            subagent_service::existing_followup_on(store, &message.request())
                .map_err(FollowupError::Store)
        })?
    };
    let retried = match existing {
        Some(receipt) => match take_wake(app, &receipt)? {
            Some(claim) => Some((receipt, claim)),
            None => return Ok(response(child, &receipt)?),
        },
        None => None,
    };
    let Admission {
        receipt,
        claim,
        reservation,
        wake,
        ids,
    } = admit(app, child, &message, retried)?;
    if let Some(claim) = claim {
        let (cancel, cancelled) = watch::channel(false);
        let wake_cancelled = wake.cancellation();
        let pending = PendingFollowup {
            app: Arc::clone(app),
            message: receipt.message.clone(),
            child: child.clone(),
            execution: ids.execution.clone(),
            cancelled: cancelled.clone(),
            wake_cancelled: wake_cancelled.clone(),
            armed: true,
        };
        let owned = OwnedRun {
            app: Arc::clone(app),
            message: receipt.message.clone(),
            child: child.clone(),
            execution: ids.execution.clone(),
        };
        let cancel_work = owned.clone().on_shutdown(cancel);
        let failed = owned.on_failure(cancelled.clone(), wake_cancelled.clone());
        let application = Arc::clone(app);
        let target = child.clone();
        let principal = principal.clone();
        let message = receipt.message.clone();
        let completion = wake.completion();
        reservation.submit_shutdown(
            ids.execution.clone(),
            Box::pin(async move {
                let (_completion, _claim) = (completion, claim);
                if let Err(error) = drive(
                    &application,
                    &target,
                    &message,
                    principal,
                    ids,
                    wake,
                    cancelled,
                    wake_cancelled,
                    pending,
                )
                .await
                {
                    application.hub.invalidate_session_because(
                        &target,
                        &format!("agent followup could not start: {error}"),
                    );
                }
            }),
            cancel_work,
            failed,
        );
        app.agent_activity.send_replace(());
    }
    Ok(response(child, &receipt)?)
}

/// The admitted followup run whose shutdown and start failure settle its
/// durable intent.
#[derive(Clone)]
struct OwnedRun {
    app: Arc<ServerApplication>,
    message: MessageId,
    child: SessionId,
    execution: ExecutionId,
}

impl OwnedRun {
    /// Stop the child execution and cancel the queued followup.
    fn on_shutdown(
        self,
        cancel: watch::Sender<bool>,
    ) -> Arc<dyn Fn(super::lifecycle::StopReason) + Send + Sync> {
        Arc::new(move |reason| {
            let _settled = self
                .app
                .executor
                .shutdown(&self.child, &self.execution, reason);
            cancel.send_replace(true);
            if let Err(error) =
                cancel_queued(&self.app, &self.message, FollowupCancelReason::Interrupted)
            {
                self.app.hub.invalidate_session_because(
                    &self.child,
                    &format!("followup cancellation failed: {error}"),
                );
            }
        })
    }

    /// Abandon a run that could not start, naming an interruption when either
    /// cancellation signal fired first.
    fn on_failure(
        self,
        cancelled: watch::Receiver<bool>,
        wake_cancelled: watch::Receiver<bool>,
    ) -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(move || {
            let reason = if *cancelled.borrow() || *wake_cancelled.borrow() {
                FollowupCancelReason::Interrupted
            } else {
                FollowupCancelReason::Unavailable
            };
            if let Err(error) = abandon(
                &self.app,
                &self.message,
                &self.child,
                &self.execution,
                reason,
            ) {
                self.app.hub.invalidate_session_because(
                    &self.child,
                    &format!("followup abandonment failed: {error}"),
                );
            }
        })
    }
}

fn cancel_queued(
    app: &ServerApplication,
    message: &MessageId,
    reason: FollowupCancelReason,
) -> Result<(), FollowupError> {
    let (message, generation, now) = (
        message.clone(),
        app.runtime_generation,
        app.clock.now().as_millis(),
    );
    on_writer(app, move |inbox| {
        subagent_service::cancel_followup_on(inbox.store_mut(), &message, generation, reason, now)
            .map_err(FollowupError::Store)
    })?;
    app.agent_activity.send_replace(());
    Ok(())
}

fn abandon(
    app: &ServerApplication,
    message: &MessageId,
    child: &SessionId,
    execution: &ExecutionId,
    reason: FollowupCancelReason,
) -> Result<(), FollowupError> {
    let owned = message.clone();
    let run = on_writer(app, move |inbox| {
        let store = inbox.store();
        match subagent_service::followup_on(store, &owned)?
            .ok_or(FollowupError::MissingIntent)?
            .state
        {
            FollowupState::Started(operation) => {
                subagent_service::followup_run_on(store, &operation).map_err(FollowupError::Store)
            }
            _ => Ok(None),
        }
    })?;
    if let Some(run) = run {
        if run.child != *child || run.execution != *execution {
            return Err(FollowupError::RunBindingMismatch);
        }
        let terminal = match reason {
            FollowupCancelReason::Interrupted => {
                grapt_session::subagent::SubagentTerminal::Cancelled(
                    grapt_session::subagent::SubagentCancelReason::Interrupted,
                )
            }
            FollowupCancelReason::ProcessLoss => {
                grapt_session::subagent::SubagentTerminal::Cancelled(
                    grapt_session::subagent::SubagentCancelReason::ProcessLoss,
                )
            }
            FollowupCancelReason::Unavailable => {
                grapt_session::subagent::SubagentTerminal::Failed {
                    error: "the owned followup execution was abandoned".into(),
                }
            }
        };
        subagent::settle_checked(app, &run.operation, &terminal)?;
        if reason == FollowupCancelReason::Unavailable {
            app.executor.observe_abandoned(child, execution);
        }
    } else {
        cancel_queued(app, message, reason)?;
    }
    Ok(())
}

struct PendingFollowup {
    app: Arc<ServerApplication>,
    message: MessageId,
    child: SessionId,
    execution: ExecutionId,
    cancelled: watch::Receiver<bool>,
    wake_cancelled: watch::Receiver<bool>,
    armed: bool,
}

impl Drop for PendingFollowup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let reason = if *self.cancelled.borrow() || *self.wake_cancelled.borrow() {
            FollowupCancelReason::Interrupted
        } else {
            FollowupCancelReason::Unavailable
        };
        if let Err(error) = abandon(
            &self.app,
            &self.message,
            &self.child,
            &self.execution,
            reason,
        ) {
            self.app.hub.invalidate_session_because(
                &self.child,
                &format!("owned followup cleanup failed: {error}"),
            );
        }
    }
}

fn claim_with_custody(
    app: &ServerApplication,
    guard: &wake_custody::WakeGuard,
    child: &SessionId,
    message: &MessageId,
    ids: &RunIds,
) -> Result<(FollowupDecision, grapt_types::AgentId), FollowupError> {
    guard.require_session(child)?;
    let record = app.session_record_on_writer(child)?;
    let agent = grapt_types::AgentId::new(record.agent.unwrap_or_else(|| "default".into()))
        .ok_or(FollowupError::ChildAgentId)?;
    let model = app
        .executor
        .session_target(record.model.as_ref())
        .map_err(FollowupError::ModelTarget)?;
    let (child, message, claimant) = (child.clone(), message.clone(), agent.clone());
    let (operation, subagent, graph) = (
        ids.operation.clone(),
        ids.subagent.clone(),
        ids.graph.clone(),
    );
    let (execution, input, input_event) = (
        ids.execution.clone(),
        ids.input.clone(),
        ids.input_event.clone(),
    );
    let (generation, created_ms) = (app.runtime_generation, app.clock.now().as_millis());
    // The child check and the claim share one writer turn.
    let decision = on_writer(app, move |inbox| {
        let context = subagent_service::child_context_on(inbox.store(), &child)?
            .ok_or(FollowupError::ChildTargetChanged)?;
        let admission = SubagentAdmission {
            operation,
            subagent,
            child,
            parent: context.parent,
            agent: claimant,
            model,
            description: "Agent followup".into(),
            mode: SubagentMode::Background,
            tool_call: None,
            effective_graph: graph,
        };
        subagent_service::claim_followup_on(
            inbox.store_mut(),
            &FollowupStart {
                message: &message,
                generation,
                admission: &admission,
                execution: &execution,
                input: &input,
                input_event: &input_event,
                created_ms,
            },
        )
        .map_err(FollowupError::Store)
    })?;
    Ok((decision, agent))
}

#[allow(
    clippy::too_many_arguments,
    reason = "one bounded followup custody transfer"
)]
async fn drive(
    app: &ServerApplication,
    child: &SessionId,
    message: &MessageId,
    principal: SealedPrincipal,
    ids: RunIds,
    wake: wake_custody::WakeReservation,
    mut cancelled: watch::Receiver<bool>,
    mut wake_cancelled: watch::Receiver<bool>,
    mut pending: PendingFollowup,
) -> Result<(), FollowupError> {
    let mut activity = app.agent_activity.subscribe();
    loop {
        if *cancelled.borrow() || *wake_cancelled.borrow() {
            return Ok(());
        }
        let (owner, owned) = (child.clone(), message.clone());
        let next = on_writer(app, move |inbox| {
            subagent_service::next_followup_on(inbox.store(), &owner).map_err(FollowupError::Store)
        })?;
        if next.as_ref().is_some_and(|next| next.message == *message) {
            break;
        }
        let state = on_writer(app, move |inbox| {
            subagent_service::followup_on(inbox.store(), &owned).map_err(FollowupError::Store)
        })?
        .ok_or(FollowupError::FollowupDisappeared)?
        .state;
        if state != FollowupState::Queued {
            pending.armed = false;
            return Ok(());
        }
        tokio::select! {biased;
            _=cancelled.changed()=>return Ok(()),
            _=wake_cancelled.changed()=>return Ok(()),
            result=activity.changed()=>{result.map_err(FollowupError::ActivityClosed)?;},
        }
    }
    let (started, _accepted) = super::execution_started::Started::channel();
    let Some(guard) = wake.enter(&started, cancelled.clone()).await? else {
        return Ok(());
    };
    loop {
        if *cancelled.borrow() || *wake_cancelled.borrow() {
            return Ok(());
        }
        let (decision, agent) = claim_with_custody(app, &guard, child, message, &ids)?;
        match decision {
            FollowupDecision::Waiting => tokio::select! {biased;
                _=cancelled.changed()=>return Ok(()),
                _=wake_cancelled.changed()=>return Ok(()),
                result=activity.changed()=>{result.map_err(FollowupError::ActivityClosed)?;},
            },
            FollowupDecision::Consumed
            | FollowupDecision::Cancelled(_)
            | FollowupDecision::AlreadyStarted => {
                pending.armed = false;
                app.agent_activity.send_replace(());
                return Ok(());
            }
            FollowupDecision::Started {
                run,
                prompt: _,
                new_input,
            } => {
                let background = background_child::BackgroundChild::for_followup(
                    app,
                    &run,
                    cancelled.clone(),
                    wake_cancelled,
                );
                pending.armed = false;
                if new_input {
                    let (hub, owner, seq) = (Arc::clone(&app.hub), child.clone(), run.admitted_seq);
                    // The input is durable either way; an unread one leaves
                    // the stream stale rather than failing the run.
                    if let Err(error) = on_writer(app, move |inbox| {
                        input_events::publish(inbox, &hub, &owner, seq);
                        Ok(())
                    }) {
                        app.hub.invalidate_session_because(
                            child,
                            &format!(
                                "session {child}: the followup input was not published: {error}"
                            ),
                        );
                    }
                }
                app.agent_activity.send_replace(());
                let (started, _accepted) = super::execution_started::Started::channel();
                app.execute_owned_prompt(
                    ExecutionRequest {
                        started,
                        wake: Some(wake_custody::WakeCustody::Acquired(guard)),
                        external_notice: None,
                        session: run.child,
                        admission_seq: run.admitted_seq,
                        input: run.input,
                        interrupted: cancelled,
                        principal,
                        agent,
                        execution: run.execution,
                    },
                    Some(background),
                )
                .await;
                return Ok(());
            }
        }
    }
}
