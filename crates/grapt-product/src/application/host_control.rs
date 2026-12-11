//! Authenticated external-host control reuses the sole durable input queue.
use std::path::Path;
use std::sync::Arc;

use grapt_api::wire::{
    ApplicationFuture, HostControlRequest, HostControlResponse, HostInputReadbackDto,
    HostNoticeBindingDto, HostServiceIdentityDto, NativeNoticeRequestDto,
    SessionLookupApplicationError, SessionPromptApplicationError,
};
use grapt_api::SealedPrincipal;
use grapt_store::AggregateId;
use grapt_types::{ClockAuthority, DeliveryMode, EventId, MessageId, SessionId};
use serde_json::json;

use super::ServerApplication;
use crate::stateengine::native_notice_fence::{AdmittedNotice, PreparedNotice};
use crate::{
    host_registration::{refusal, service_identity},
    wire_dto::{decode, ready},
};

#[cfg(test)]
pub(crate) mod tests;

impl grapt_api::wire::HostControlApplicationPort for ServerApplication {
    fn host_control(
        &self,
        principal: SealedPrincipal,
        request: HostControlRequest,
    ) -> ApplicationFuture<HostControlResponse, SessionPromptApplicationError> {
        if !self.external_host {
            return ready(Err(refusal("external-host control is not enabled")));
        }
        match request {
            HostControlRequest::Resume { session, request } => {
                // Resume waits on the writer twice; it runs on the blocking
                // pool, never on the worker that polls this future.
                let application = self.clone();
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        application.resume_host_native_mail(session.as_inner(), request)
                    })
                    .await
                    .map_err(refusal)?
                    .map(HostControlResponse::Binding)
                })
            }
            HostControlRequest::Input { session, input } => {
                let application = self.clone();
                Box::pin(async move {
                    application
                        .host_input_readback(session.into_inner(), input.into_inner())
                        .await
                        .map(HostControlResponse::Acceptance)
                })
            }
            HostControlRequest::Binding { session } => {
                let application = self.clone();
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        application.host_notice_binding(session.as_inner())
                    })
                    .await
                    .map_err(refusal)?
                    .map(HostControlResponse::Binding)
                })
            }
            HostControlRequest::Notice { session, request } => {
                let application = self.clone();
                Box::pin(async move {
                    application
                        .offer_host_notice(principal, session.into_inner(), request)
                        .await
                        .map(HostControlResponse::Acceptance)
                })
            }
        }
    }
}

impl ServerApplication {
    pub(crate) fn host_service_identity(
        &self,
    ) -> Result<HostServiceIdentityDto, SessionPromptApplicationError> {
        service_identity(&self.service_root, &self.ids)
    }

    async fn host_input_readback(
        &self,
        session: SessionId,
        input: MessageId,
    ) -> Result<HostInputReadbackDto, SessionPromptApplicationError> {
        let application = self.clone();
        tokio::task::spawn_blocking(move || application.read_host_input(session, input))
            .await
            .map_err(refusal)?
    }

    fn read_host_input(
        &self,
        session: SessionId,
        input: MessageId,
    ) -> Result<HostInputReadbackDto, SessionPromptApplicationError> {
        self.host_record(&session)?;
        let service = self.host_service_identity()?;
        // This route recovers an uncertain admission by its original key.
        // Independent history readers can all be busy after that commit.
        let receipt = self
            .control_gateway()
            .exclusive_blocking(move |inbox| inbox.input_acceptance(&session, &input))
            .map_err(refusal)?
            .map_err(refusal)?;
        let data = receipt.map(|receipt| {
            json!({
                "id":receipt.input.as_str(),
                "sessionID":receipt.session.as_str(),
                "admittedSeq":receipt.seq,
                "timeCreated":receipt.created_ms,
                "kind":match receipt.kind {
                    grapt_session::inbox::PromotedInputKind::User => "user",
                    grapt_session::inbox::PromotedInputKind::Synthetic => "synthetic",
                },
                "text":receipt.text,
                "delivery":match receipt.delivery {
                    DeliveryMode::Steer => "steer",
                    DeliveryMode::Queue => "queue",
                },
                "metadata":receipt.metadata,
            })
        });
        let after = self.host_service_identity()?;
        if serde_json::to_value(&service).map_err(refusal)?
            != serde_json::to_value(after).map_err(refusal)?
        {
            return Err(refusal(
                "service identity changed during admission readback",
            ));
        }
        decode(json!({"service":service,"data":data})).map_err(refusal)
    }

    pub(crate) fn host_notice_binding(
        &self,
        session: &SessionId,
    ) -> Result<HostNoticeBindingDto, SessionPromptApplicationError> {
        self.host_record(session)?;
        let service = self.host_service_identity()?;
        let custody = Arc::clone(&self.session_capabilities);
        let target_session = session.clone();
        // The target fence and private capability must come from one binding.
        let (target, binding, status, hold) = self
            .control_gateway()
            .exclusive_blocking(move |inbox| {
                let custody = custody
                    .lock()
                    .map_err(|_| refusal("Session capability custody is unavailable"))?;
                let bound = custody.values.contains_key(&target_session)
                    && custody.native_principals.contains_key(&target_session);
                let target = inbox
                    .native_notice_target(&target_session)
                    .map_err(refusal)?;
                let (target, binding, status) = match target {
                    Some((target, binding, held)) if bound => (
                        Some(target),
                        Some(binding),
                        if held { "held" } else { "ready" },
                    ),
                    _ => (None, None, "rebind-required"),
                };
                let hold = if target.is_some() {
                    inbox.native_mail_hold(&target_session).map_err(refusal)?
                } else {
                    None
                };
                Ok::<_, SessionPromptApplicationError>((target, binding, status, hold))
            })
            .map_err(refusal)??;
        decode(json!({
            "service":service,"sessionID":session.as_str(),
            "targetID":target.as_ref().map(EventId::as_str),
            "binding":binding,"status":status,"holdID":hold.as_ref().map(EventId::as_str),
        }))
        .map_err(refusal)
    }

    fn host_record(
        &self,
        session: &SessionId,
    ) -> Result<grapt_session::SessionRecord, SessionPromptApplicationError> {
        self.control_record(session).map_err(|error| match error {
            SessionLookupApplicationError::SessionNotFound(error) => {
                SessionPromptApplicationError::SessionNotFound(error)
            }
            SessionLookupApplicationError::InvalidRequest(error) => {
                refusal(error.message().get().as_str())
            }
            SessionLookupApplicationError::Unavailable => refusal("Session lookup is unavailable"),
        })
    }

    async fn offer_host_notice(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        request: NativeNoticeRequestDto,
    ) -> Result<HostInputReadbackDto, SessionPromptApplicationError> {
        let notice = PreparedNotice::prepare(&request, &self.service_root, &self.ids)?;
        self.ensure_session_writer(&session).map_err(refusal)?;
        let input = request.id().get().as_inner().clone();
        let record = self.host_record(&session)?;
        let agent = grapt_types::AgentId::new(record.agent.unwrap_or_else(|| "default".into()))
            .ok_or_else(|| refusal("Session agent identity is invalid"))?;
        let reservation = self.prompt_mailbox.reserve().map_err(refusal)?;
        let wake = self
            .wake_slots
            .reserve_for_workspace(&session, Path::new(record.placement.directory()))
            .map_err(refusal)?;
        let event = self.mint_event().map_err(refusal)?;
        let AdmittedNotice {
            sequence,
            fence,
            event,
        } = notice
            .admit(
                &self.control_gateway(),
                Arc::clone(&self.session_capabilities),
                session.clone(),
                event,
                Arc::clone(&self.clock),
            )
            .await?;
        if let Err(error) =
            event.and_then(|event| self.hub.publish(&event).map_err(|error| error.to_string()))
        {
            self.hub.invalidate_session_because(&session, &error);
        }
        self.agent_activity.send_replace(());
        if let Some(fence) = fence {
            let accepted = crate::prompt_submission::schedule_admitted(
                self,
                principal,
                crate::prompt_submission::AdmittedExecution {
                    session: session.clone(),
                    input: input.clone(),
                    seq: sequence,
                    agent,
                    reservation,
                    wake: Some(wake),
                    child_execution: None,
                    native_wake: Some(fence),
                    ended: None,
                },
            )
            .map_err(refusal)?;
            accepted
                .await
                .map_err(|_| refusal("notice custody is unconfirmed; read back its original key"))?
                .map_err(refusal)?;
        }
        self.host_input_readback(session, input).await
    }
}

/// Prepare peer writers through the same carry admission as any Session mutation.
pub(super) fn prepare_binding(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<(), crate::writer_refusal::WriterRefusal> {
    use crate::writer_refusal::{job_refusal, WriterRefusal};
    if application.external_host {
        let target = session.clone();
        let superseded = application
            .control_gateway()
            .exclusive_blocking(move |inbox| inbox.native_notice_superseded(&target))
            .map_err(WriterRefusal::Gateway)?
            .map_err(|error| job_refusal(&error, error.to_string()))?;
        for peer in superseded {
            application.ensure_session_writer(&peer)?;
        }
    }
    Ok(())
}

/// Capability replacement establishes a new target; old notices keep their old fence.
pub(super) fn select_binding(
    application: &ServerApplication,
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    session: &SessionId,
) -> Result<(), String> {
    if !application.external_host {
        return Ok(());
    }
    super::session_config::identity(inbox, session)?;
    let raw = grapt_session::instruction::InstructionService::entries(inbox.store(), session)
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|entry| entry.key.as_str() == "stateengine-identity")
        .ok_or("native notice binding is absent")?
        .value;
    let expectation = grapt_store::MailBindingExpectation::new(
        grapt_types::InstructionKey::new("stateengine-identity").ok_or("native identity key")?,
        raw,
    )
    .map_err(|error| error.to_string())?;
    let event = application.mint_event()?;
    let superseded = inbox
        .native_notice_superseded(session)
        .map_err(|error| error.to_string())?;
    for old in &superseded {
        let aggregate = AggregateId::Session(old.clone());
        // A peer selected since preflight must be prepared on a fresh request;
        // never bypass carry verification by electing it under this lock.
        inbox
            .store()
            .fencing_token(&aggregate)
            .map_err(|error| error.to_string())?;
    }
    inbox
        .select_native_mail_target(
            session,
            &superseded,
            &expectation.fingerprint(),
            &event,
            application.clock.now().as_millis(),
        )
        .map_err(|error| error.to_string())
}
