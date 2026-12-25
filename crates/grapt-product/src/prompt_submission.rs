use grapt_api::wire::{
    ApplicationFuture, PromptRequestDto, PromptResponseDto, SessionPromptApplicationError, WireId,
};
use grapt_api::SealedPrincipal;
use grapt_runtime::SessionPorts;
use grapt_session::inbox::AdmitOutcome;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{
    ClockAuthority, DeliveryMode, DeterministicAuthorities, ExecutionId, IdAuthority, MessageId,
    SessionId,
};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;

use super::execution_port::ExecutionRequest;
use super::prompt_extensions::compose_prompt_extensions;
use super::wake_admission::should_execute;
use crate::application::{input_events, session_title, ServerApplication};
use crate::backend_result;
use crate::continuation;
use crate::sandbox_worktree_config;
use crate::wire_dto::{conflict, decode, invalid, not_found, ready};
use crate::{background_child, prompt_images, prompt_mailbox, subagent_lifecycle};

mod agent_result;
pub(crate) mod auto_resume;
mod owned {
    //! Shared service-owned execution and terminal publication for admitted work.
    use super::*;

    impl ServerApplication {
        pub(crate) async fn execute_owned_prompt(
            &self,
            request: ExecutionRequest,
            background: Option<background_child::BackgroundChild>,
        ) {
            let session = request.session.clone();
            let owner = session.clone();
            let principal = request.principal.clone();
            let start_report = request.started.clone();
            let mut background = background;
            let mut result = self.executor.run(request).await;
            if let Some(background) = &mut background {
                if let Err(error) = background.finish(&result) {
                    result = Err(backend_result::ExecutionFailure::Unpublished(error.into()));
                }
            }
            if let Err(backend_result::ExecutionFailure::Unpublished(error)) = &result {
                self.hub.invalidate_session_because(
                    &session,
                    &format!("session {session}: prompt execution failed: {error}"),
                );
            }
            // A child's end may owe its parent a wake. So may the parent's own:
            // a result that settled after its last Step found it still busy.
            let ended = match background {
                Some(_) => Some(agent_result::Ended::Child(session)),
                None => result
                    .is_ok()
                    .then_some(agent_result::Ended::Itself(session)),
            };
            // Before anyone hears the run is over: a Session its commands no
            // longer hold is idle, one they hold is not.
            self.settle_background_shells(&owner, result.is_ok()).await;
            start_report.settle(result.map_err(crate::execution_started::StartRefusal::from));
            if let Some(ended) = ended {
                self.wake_for_agent_results(principal, ended).await;
            }
        }
    }
}
mod resume_budget;
mod shell_result;
mod synthetic;

pub(crate) struct RequestedExecution {
    id: ExecutionId,
    inherited_spend: Option<grapt_runtime::SpendBudget>,
}

/// One prompt as its route received it, ready for admission.
struct PromptEntry<'a> {
    session: &'a SessionId,
    request: &'a Value,
    input: &'a MessageId,
    text: &'a str,
    delivery: DeliveryMode,
    resume: bool,
    seat_startup: bool,
    images: &'a [grapt_types::ArtifactRef],
}

/// One admitted input and the custody its execution starts with.
pub(crate) struct AdmittedExecution {
    pub(crate) session: SessionId,
    pub(crate) input: MessageId,
    pub(crate) seq: u64,
    pub(crate) agent: grapt_types::AgentId,
    pub(crate) reservation: prompt_mailbox::Reservation,
    pub(crate) wake: Option<grapt_engine::wake_custody::WakeReservation>,
    pub(crate) child_execution: Option<RequestedExecution>,
    pub(crate) native_wake: Option<crate::stateengine::native_notice_fence::ExternalNoticeFence>,
    /// Held by the scheduled task: it drops once that task has finished or
    /// was dropped, whatever it did.
    pub(crate) ended: Option<tokio::sync::oneshot::Sender<()>>,
}

impl AdmittedExecution {
    /// An execution this process starts on its own wake reservation.
    pub(crate) fn waking(
        session: SessionId,
        input: MessageId,
        seq: u64,
        agent: grapt_types::AgentId,
        reservation: prompt_mailbox::Reservation,
        wake: grapt_engine::wake_custody::WakeReservation,
    ) -> Self {
        Self {
            session,
            input,
            seq,
            agent,
            reservation,
            wake: Some(wake),
            child_execution: None,
            native_wake: None,
            ended: None,
        }
    }
}

impl ServerApplication {
    pub(crate) fn submit_prompt(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: PromptRequestDto,
    ) -> ApplicationFuture<PromptResponseDto, SessionPromptApplicationError> {
        self.submit_prompt_run(principal, session_id, request, None)
    }

    /// The operation's initial tool prompt owns this exact execution. Human
    /// followups use normal Session admission without settling that operation.
    pub(crate) fn submit_child_prompt(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: PromptRequestDto,
        execution: ExecutionId,
    ) -> ApplicationFuture<PromptResponseDto, SessionPromptApplicationError> {
        let application = self.clone();
        Box::pin(async move {
            let session = session_id.as_inner();
            let record = application.prompt_record(session)?;
            let child = RequestedExecution {
                id: execution,
                inherited_spend: record
                    .parent
                    .as_ref()
                    .and_then(|parent| application.executor.active_spend_budget(parent)),
            };
            let root = Path::new(record.placement.directory());
            let sandbox = application
                .executor
                .windows_sandbox_check(root, Path::new(&application.catalog_snapshot().directory));
            sandbox_worktree_config::observe_with(
                &application.sandbox_worktree_notices,
                session,
                root,
                sandbox,
                application.ensure_session_writer(session),
            )
            .await;
            application
                .submit_prompt_run(principal, session_id, request, Some(child))
                .await
        })
    }

    fn parse_prompt_input(
        &self,
        request: &Value,
    ) -> Result<(String, MessageId, Option<DeliveryMode>, bool), SessionPromptApplicationError>
    {
        let text = request
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                SessionPromptApplicationError::InvalidRequest(invalid("prompt text is absent"))
            })?;
        let text = compose_prompt_extensions(request, text)
            .map_err(|error| SessionPromptApplicationError::InvalidRequest(invalid(error)))?;
        let input = request
            .get("id")
            .and_then(Value::as_str)
            .map(|raw| {
                raw.parse::<MessageId>()
                    .map_err(|_| "prompt id is invalid".to_owned())
            })
            .transpose()
            .and_then(|value| match value {
                Some(value) => Ok(value),
                None => format!("msg_{}", self.ids.mint().as_str())
                    .parse()
                    .map_err(|_| "minted prompt id is invalid".to_owned()),
            })
            .map_err(|error| SessionPromptApplicationError::InvalidRequest(invalid(error)))?;
        let delivery = match request.get("delivery").and_then(Value::as_str) {
            Some("steer") => Some(DeliveryMode::Steer),
            Some("queue") => Some(DeliveryMode::Queue),
            None => None,
            Some(_) => {
                return Err(SessionPromptApplicationError::InvalidRequest(invalid(
                    "delivery is invalid",
                )));
            }
        };
        let resume = request
            .get("resume")
            .and_then(Value::as_bool)
            .is_none_or(|value| value);
        Ok((text, input, delivery, resume))
    }

    fn resolve_delivery_and_verify_effects(
        &self,
        session: &SessionId,
        input: &MessageId,
        requested_delivery: Option<DeliveryMode>,
        seat_startup: bool,
    ) -> Result<DeliveryMode, SessionPromptApplicationError> {
        self.ensure_session_writer(session)
            .map_err(|error| SessionPromptApplicationError::Conflict(conflict(error)))?;
        // Busy submissions join the next safe Step. At idle, preserve queued
        // work's admission order; stable retries always keep their stored mode.
        let idle = self.coordination.wake_slots.reserve_idle(session);
        let delivery = match requested_delivery {
            Some(delivery) => delivery,
            None => {
                let (session, input) = (session.clone(), input.clone());
                // Retry lookup owns a governed transaction in the inbox.
                let admitted = self
                    .control_gateway()
                    .exclusive_blocking(move |inbox| inbox.admitted_delivery(&session, &input))
                    .map_err(|error| SessionPromptApplicationError::Conflict(conflict(error)))?;
                match admitted {
                    Ok(Some(delivery)) => delivery,
                    Ok(None) if seat_startup || idle.is_ok() => DeliveryMode::Queue,
                    Ok(None) => DeliveryMode::Steer,
                    Err(error) => {
                        return Err(SessionPromptApplicationError::Conflict(conflict(error)));
                    }
                }
            }
        };
        // A run lost with its process blocks every request. Refuse here, where
        // the user sees the way out, instead of queueing a prompt that fails.
        // A live composition's nested calls also lack terminals until they
        // settle, so only an idle Session's unresolved starts are lost runs.
        if let Ok(idle) = idle {
            let target = session.clone();
            let resolved = self
                .control_gateway()
                .exclusive_blocking(move |inbox| {
                    continuation::require_resolved_effects(inbox.store(), &target)
                })
                .map_err(|error| SessionPromptApplicationError::Conflict(conflict(error)))?;
            drop(idle);
            resolved.map_err(|error| SessionPromptApplicationError::Conflict(conflict(error)))?;
        }
        Ok(delivery)
    }

    fn capture_and_reserve_prompt(
        &self,
        session: &SessionId,
        request: &Value,
        (directory, artifacts): (&str, &FilesystemArtifactStore),
        child_execution: Option<&ExecutionId>,
    ) -> Result<
        (
            Vec<grapt_types::ArtifactRef>,
            prompt_mailbox::Reservation,
            grapt_engine::wake_custody::WakeReservation,
        ),
        SessionPromptApplicationError,
    > {
        let images = prompt_images::capture(artifacts, request)
            .map_err(|error| SessionPromptApplicationError::InvalidRequest(invalid(error)))?;
        let claim = if child_execution.is_some() {
            subagent_lifecycle::claim_single_prompt(
                &self.control_gateway(),
                &self.clock,
                self.coordination.runtime_generation,
                session,
            )
        } else {
            let executor = Arc::clone(&self.executor);
            let target = session.clone();
            subagent_lifecycle::allow_human_prompt(
                &self.control_gateway(),
                self.coordination.runtime_generation,
                move || {
                    executor
                        .active_executions()
                        .into_iter()
                        .any(|(held, _)| held == target)
                },
                session,
            )
        };
        claim.map_err(|error| SessionPromptApplicationError::Conflict(conflict(error)))?;
        let reservation = self
            .coordination
            .prompt_mailbox
            .reserve()
            .map_err(|error| SessionPromptApplicationError::Conflict(conflict(error)))?;
        let wake = self
            .coordination
            .wake_slots
            .reserve_for_workspace(session, Path::new(directory))
            .map_err(|error| SessionPromptApplicationError::Conflict(conflict(error)))?;
        Ok((images, reservation, wake))
    }

    fn prompt_record(
        &self,
        session: &SessionId,
    ) -> Result<grapt_session::SessionRecord, SessionPromptApplicationError> {
        self.control_record(session).map_err(|error| match error {
            grapt_api::wire::SessionLookupApplicationError::SessionNotFound(_) => {
                SessionPromptApplicationError::SessionNotFound(not_found(session))
            }
            other => SessionPromptApplicationError::Conflict(conflict(format!("{other:?}"))),
        })
    }

    fn prepare_prompt_session(
        &self,
        session: &SessionId,
        request: PromptRequestDto,
    ) -> Result<(Value, String, grapt_types::AgentId), SessionPromptApplicationError> {
        let request = serde_json::to_value(request).map_err(|error| {
            SessionPromptApplicationError::InvalidRequest(invalid(error.to_string()))
        })?;
        let _ = grapt_session::inbox::admission::options::max_steps(request.get("metadata"))
            .map_err(|error| SessionPromptApplicationError::InvalidRequest(invalid(error)))?;
        let _ =
            grapt_session::inbox::admission::options::background_timeout(request.get("metadata"))
                .map_err(|error| SessionPromptApplicationError::InvalidRequest(invalid(error)))?;
        grapt_session::inbox::admission::options::parse_usd_limit(request.get("maxBudgetUsd"))
            .map_err(|error| {
                SessionPromptApplicationError::InvalidRequest(invalid(error.to_string()))
            })?;
        let record = self.prompt_record(session)?;
        if record.launch.is_none() {
            self.coordination
                .launches
                .decide_without_fact(session, self.hub.windows().has_window(session));
        }
        let agent = grapt_types::AgentId::new(record.agent.unwrap_or_else(|| "default".to_owned()))
            .ok_or_else(|| {
                SessionPromptApplicationError::InvalidRequest(invalid(
                    "session agent identity is invalid",
                ))
            })?;
        Ok((request, record.placement.directory().to_owned(), agent))
    }

    fn submit_prompt_run(
        &self,
        principal: SealedPrincipal,
        session_id: WireId<SessionId>,
        request: PromptRequestDto,
        child_execution: Option<RequestedExecution>,
    ) -> ApplicationFuture<PromptResponseDto, SessionPromptApplicationError> {
        let session = session_id.into_inner();
        let (request, directory, agent) = match self.prepare_prompt_session(&session, request) {
            Ok(prepared) => prepared,
            Err(error) => return ready(Err(error)),
        };
        let seat_startup =
            request.pointer("/metadata/origin").and_then(Value::as_str) == Some("seat-startup");
        let (text, input, requested_delivery, resume) = match self.parse_prompt_input(&request) {
            Ok(parsed) => parsed,
            Err(error) => return ready(Err(error)),
        };
        let delivery = match self.resolve_delivery_and_verify_effects(
            &session,
            &input,
            requested_delivery,
            seat_startup,
        ) {
            Ok(delivery) => delivery,
            Err(error) => return ready(Err(error)),
        };
        // Held until the prompt naming its images has committed.
        let artifacts = self.executor.artifacts().for_session(&session);
        let (images, reservation, wake) = match self.capture_and_reserve_prompt(
            &session,
            &request,
            (&directory, &artifacts),
            child_execution.as_ref().map(|child| &child.id),
        ) {
            Ok(reserved) => reserved,
            Err(error) => return ready(Err(error)),
        };
        let (seq, body, should_exec) = match admit_prompt_entry(
            self,
            PromptEntry {
                session: &session,
                request: &request,
                input: &input,
                text: &text,
                delivery,
                resume,
                seat_startup,
                images: &images,
            },
        ) {
            Ok(admitted) => admitted,
            Err(error) => return ready(Err(error)),
        };
        let respond = |body: Value| {
            decode(body)
                .map_err(|error| SessionPromptApplicationError::InvalidRequest(invalid(error)))
        };
        if !should_exec {
            return ready(respond(body));
        }
        let accepted = match schedule_admitted(
            self,
            principal,
            AdmittedExecution {
                session,
                input,
                seq,
                agent,
                reservation,
                wake: Some(wake),
                child_execution,
                native_wake: None,
                ended: None,
            },
        ) {
            Ok(accepted) => accepted,
            Err(error) => {
                return ready(Err(SessionPromptApplicationError::Conflict(conflict(
                    error,
                ))));
            }
        };
        Box::pin(async move {
            let queued = accepted
                .await
                .map_err(|_| {
                    SessionPromptApplicationError::Conflict(conflict(
                        "execution owner closed before accepting custody",
                    ))
                })?
                .map_err(|error| SessionPromptApplicationError::Conflict(conflict(error)))?;
            let mut body = body;
            if let Some(reason) = queued {
                body["queued"] = json!({ "reason": reason });
            }
            respond(body)
        })
    }

    fn build_prompt_response_body(
        session: &SessionId,
        input: &MessageId,
        text: &str,
        seq: u64,
        created_ms: i64,
        delivery: DeliveryMode,
        origin: grapt_session::inbox::UserInputOrigin,
    ) -> Value {
        let mut body = json!({
            "data": {
                "admittedSeq": seq,
                "id": input.as_str(),
                "sessionID": session.as_str(),
                "timeCreated": created_ms as f64,
                "type": "user",
                "data": {"text": text},
                "delivery": match delivery { DeliveryMode::Steer => "steer", DeliveryMode::Queue => "queue" },
            }
        });
        if origin == grapt_session::inbox::UserInputOrigin::SeatStartup {
            body["data"]["data"]["metadata"] = json!({"origin":"seat-startup"});
        }
        body
    }

    async fn acquire_wake_custody(
        &self,
        native_wake: &Option<crate::stateengine::native_notice_fence::ExternalNoticeFence>,
        wake: Option<grapt_engine::wake_custody::WakeReservation>,
        started: &super::execution_started::Started,
        receiver: watch::Receiver<bool>,
    ) -> Option<Option<grapt_engine::wake_custody::WakeCustody>> {
        let Some(fence) = native_wake else {
            return Some(wake.map(grapt_engine::wake_custody::WakeCustody::Reserved));
        };
        let Some(reservation) = wake else {
            started.settle_queued("Native inbox execution custody is unavailable.".into());
            return None;
        };
        let acquired = match reservation.enter(|| started.settle(Ok(())), receiver).await {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                started.settle(Ok(()));
                return None;
            }
            Err(reason) => {
                started.settle_queued(reason.to_string());
                return None;
            }
        };
        if let Err(refusal) = fence.validate_after_wait().await {
            started.settle_queued(refusal.to_string());
            return None;
        }
        Some(Some(grapt_engine::wake_custody::WakeCustody::Acquired(
            acquired,
        )))
    }
}

fn admit_prompt_entry(
    app: &ServerApplication,
    entry: PromptEntry<'_>,
) -> Result<(u64, Value, bool), SessionPromptApplicationError> {
    let PromptEntry {
        session,
        request,
        input,
        text,
        delivery,
        resume,
        seat_startup,
        images,
    } = entry;
    let max_steps = grapt_session::inbox::admission::options::max_steps(request.get("metadata"))
        .map_err(|error| SessionPromptApplicationError::InvalidRequest(invalid(error)))?;
    let background_timeout =
        grapt_session::inbox::admission::options::background_timeout(request.get("metadata"))
            .map_err(|error| SessionPromptApplicationError::InvalidRequest(invalid(error)))?;
    let max_budget_usd =
        grapt_session::inbox::admission::options::parse_usd_limit(request.get("maxBudgetUsd"))
            .map_err(|error| {
                SessionPromptApplicationError::InvalidRequest(invalid(error.to_string()))
            })?;
    let origin = if seat_startup {
        grapt_session::inbox::UserInputOrigin::SeatStartup
    } else {
        grapt_session::inbox::UserInputOrigin::Human
    };
    let owner = app.clone();
    let admitted_session = session.clone();
    let admitted_input = input.clone();
    let admitted_text = text.to_owned();
    let admitted_images = images.to_vec();
    let (admission, seq, created_ms) = app
        .control_gateway()
        .exclusive_blocking(move |inbox| {
            let authorities = DeterministicAuthorities::new(&*owner.clock, &*owner.ids);
            let admission = SessionPorts::new(inbox, &authorities)
                .prompt_with_options(
                    &admitted_session,
                    admitted_input.clone(),
                    &admitted_text,
                    delivery,
                    resume,
                    grapt_session::inbox::UserInputOptions {
                        images: &admitted_images,
                        origin,
                        max_steps,
                        max_budget_usd,
                        background_timeout,
                    },
                )
                .map_err(|error| error.to_string())?;
            let (seq, created_ms) = match &admission.outcome {
                AdmitOutcome::Admitted { seq, .. } => {
                    input_events::publish(inbox, &owner.hub, &admitted_session, *seq);
                    (*seq, admission.created_ms)
                }
                AdmitOutcome::Reconciled { .. } => {
                    let coordinates = inbox
                        .admission_coordinates_in(&admitted_session, &admitted_input)
                        .map_err(|error| error.to_string())?;
                    (coordinates.seq, coordinates.created_ms)
                }
            };
            Ok::<_, String>((admission, seq, created_ms))
        })
        .map_err(|error| SessionPromptApplicationError::Conflict(conflict(error)))?
        .map_err(|error| SessionPromptApplicationError::Conflict(conflict(error)))?;
    if matches!(admission.outcome, AdmitOutcome::Admitted { .. }) {
        app.coordination.notify_activity();
    }
    session_title::automatic(app, session);
    let body = ServerApplication::build_prompt_response_body(
        session, input, text, seq, created_ms, delivery, origin,
    );
    Ok((seq, body, should_execute(&admission.outcome)))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ScheduleAdmittedError {
    #[error("{0}")]
    BackgroundChild(#[from] background_child::BackgroundChildError),
    #[error("{0}")]
    Identity(#[from] crate::application::IdentityMintError),
}

/// Hand one admitted execution to the prompt driver.
pub(crate) fn schedule_admitted(
    app: &ServerApplication,
    principal: SealedPrincipal,
    admitted: AdmittedExecution,
) -> Result<
    tokio::sync::oneshot::Receiver<Result<Option<String>, crate::execution_started::StartRefusal>>,
    ScheduleAdmittedError,
> {
    // A refusal drops these in reverse, so `ended` is released first.
    let AdmittedExecution {
        session,
        input,
        seq,
        agent,
        reservation,
        wake,
        child_execution,
        native_wake,
        ended,
    } = admitted;
    let (cancel, receiver) = watch::channel(false);
    let stop_waiter = cancel.clone();
    let background = match &child_execution {
        Some(child) => background_child::BackgroundChild::for_execution(
            background_host(app),
            &session,
            seq,
            &child.id,
            receiver.clone(),
        )?,
        None => None,
    };
    let (execution, inherited_spend) = match child_execution {
        Some(child) => (child.id, child.inherited_spend),
        None => (app.mint_execution()?, None),
    };
    let executor = Arc::clone(&app.executor);
    let cancel_executor = Arc::clone(&executor);
    let cancel_session = session.clone();
    let cancel_execution = execution.clone();
    let cancel = Arc::new(move |reason| {
        let _already_settled = cancel_executor.shutdown(&cancel_session, &cancel_execution, reason);
        stop_waiter.send_replace(true);
    });
    let (started, accepted) = super::execution_started::Started::channel();
    let hub = Arc::clone(&app.hub);
    let failed_start = started.clone();
    let failed_hub = Arc::clone(&hub);
    let failed_executor = Arc::clone(&executor);
    let failed_session = session.clone();
    let failed_execution = execution.clone();
    let failed = Arc::new(move || {
        failed_start.settle(Err(crate::execution_started::StartRefusal::TaskNotSettled));
        failed_executor.observe_abandoned(&failed_session, &failed_execution);
        failed_hub.invalidate_session_because(&failed_session, &format!(
            "session {failed_session}: prompt task for execution {failed_execution} did not settle normally"
        ));
    });
    reservation.submit_shutdown(
        execution.clone(),
        Box::pin({
            let application = app.clone();
            let completion = wake.as_ref().map(|wake| wake.completion());
            async move {
                let mut completion = completion;
                let _ended = ended;
                let Some(wake) = application
                    .acquire_wake_custody(&native_wake, wake, &started, receiver.clone())
                    .await
                else {
                    return;
                };
                // When no background child settlement follows `executor.run`,
                // hand the wake completion into the executor so it releases
                // atomically with the active-execution entry.
                let wake_completion = if background.is_none() {
                    completion.take()
                } else {
                    None
                };
                let _retained_completion = completion;
                application
                    .execute_owned_prompt(
                        ExecutionRequest {
                            started,
                            wake,
                            wake_completion,
                            external_notice: native_wake,
                            inherited_spend,
                            session,
                            input,
                            interrupted: receiver,
                            principal,
                            agent,
                            execution,
                        },
                        background,
                    )
                    .await;
            }
        }),
        cancel,
        failed,
    );
    Ok(accepted)
}

pub(crate) fn background_host(app: &ServerApplication) -> background_child::BackgroundHost {
    let render_app = app.clone();
    let credentials = app.providers.snapshot().credential_environment();
    background_child::BackgroundHost {
        gateway: app.inbox_gateway(),
        clock: Arc::clone(&app.clock),
        ids: Arc::clone(&app.ids),
        hub: Arc::clone(&app.hub),
        agent_activity: app.coordination.agent_activity.clone(),
        runtime_generation: app.coordination.runtime_generation,
        artifacts: app.executor.artifacts().shared_clone(),
        render_assistant: Arc::new(move |child, candidate| {
            render_app
                .assistant_json(child, candidate)
                .map_err(|error| subagent_lifecycle::ChildOutcome::Failed(error.to_string()))
        }),
        mask: Arc::new(move |text| crate::tools::redact_report(text, &credentials)),
    }
}
