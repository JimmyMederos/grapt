//! Authenticated external-host control reuses the sole durable input queue.
use std::path::Path;
use std::sync::Arc;

use grapt_api::u3a::{
    ApplicationFuture, HostControlRequest, HostControlResponse, HostInputReadbackDto,
    HostNoticeBindingDto, HostServiceIdentityDto, NativeNoticeRequestDto,
    SessionPromptApplicationError,
};
use grapt_api::SealedPrincipal;
use grapt_store::AggregateId;
use grapt_types::{ClockAuthority, DeliveryMode, EventId, MessageId, SessionId};
use serde_json::json;

use super::{
    host_registration::{refusal, service_identity},
    input_events, native_mail,
    native_notice_fence::PreparedNotice,
    wire_dto::{decode, not_found, ready},
    ServerApplication,
};

impl grapt_api::u3a::HostControlApplicationPort for ServerApplication {
    fn host_control(
        &self,
        principal: SealedPrincipal,
        request: HostControlRequest,
    ) -> ApplicationFuture<HostControlResponse, SessionPromptApplicationError> {
        if !self.external_host {
            return ready(Err(refusal("external-host control is not enabled")));
        }
        match request {
            HostControlRequest::Resume { session, request } => ready(
                self.resume_host_native_mail(session.as_inner(), request)
                    .map(HostControlResponse::Binding),
            ),
            HostControlRequest::Input { session, input } => ready(
                self.host_input_readback(session.as_inner(), input.as_inner())
                    .map(HostControlResponse::Acceptance),
            ),
            HostControlRequest::Binding { session } => ready(
                self.host_notice_binding(session.as_inner())
                    .map(HostControlResponse::Binding),
            ),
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
    pub(super) fn host_service_identity(
        &self,
    ) -> Result<HostServiceIdentityDto, SessionPromptApplicationError> {
        service_identity(&self.service_root, &self.ids)
    }

    fn host_input_readback(
        &self,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<HostInputReadbackDto, SessionPromptApplicationError> {
        self.get_record(session)
            .map_err(|_| SessionPromptApplicationError::SessionNotFound(not_found(session)))?;
        let service = self.host_service_identity()?;
        let receipt = self
            .lock_inbox()
            .input_acceptance(session, input)
            .map_err(refusal)?;
        let data = receipt.map(|receipt| {
            json!({
                "id":receipt.input.as_str(),
                "sessionID":receipt.session.as_str(),
                "admittedSeq":receipt.seq,
                "timeCreated":receipt.created_ms,
                "kind":match receipt.kind {
                    grapt_inbox::PromotedInputKind::User => "user",
                    grapt_inbox::PromotedInputKind::Synthetic => "synthetic",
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

    pub(super) fn host_notice_binding(
        &self,
        session: &SessionId,
    ) -> Result<HostNoticeBindingDto, SessionPromptApplicationError> {
        self.get_record(session)
            .map_err(|_| SessionPromptApplicationError::SessionNotFound(not_found(session)))?;
        let service = self.host_service_identity()?;
        let inbox = self.lock_inbox();
        let custody = self
            .session_capabilities
            .lock()
            .map_err(|_| refusal("Session capability custody is unavailable"))?;
        let bound =
            custody.values.contains_key(session) && custody.native_principals.contains_key(session);
        let target = inbox.native_notice_target(session).map_err(refusal)?;
        let (target, binding, status) = match target {
            Some((target, binding, held)) if bound => (
                Some(target),
                Some(binding),
                if held { "held" } else { "ready" },
            ),
            _ => (None, None, "rebind-required"),
        };
        let hold = if target.is_some() {
            inbox.native_mail_hold(session).map_err(refusal)?
        } else {
            None
        };
        decode(json!({
            "service":service,"sessionID":session.as_str(),
            "targetID":target.as_ref().map(EventId::as_str),
            "binding":binding,"status":status,"holdID":hold.as_ref().map(EventId::as_str),
        }))
        .map_err(refusal)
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
        let record = self.get_record(&session).map_err(refusal)?;
        let agent = grapt_types::AgentId::new(record.agent.unwrap_or_else(|| "default".into()))
            .ok_or_else(|| refusal("Session agent identity is invalid"))?;
        let reservation = self.prompt_mailbox.reserve().map_err(refusal)?;
        let wake = self
            .wake_slots
            .reserve_for_workspace(&session, Path::new(record.placement.directory()))
            .map_err(refusal)?;
        let event = self.mint_event().map_err(refusal)?;
        let (sequence, fence) = notice
            .admit(
                &grapt_inbox::InboxGateway::shared(Arc::clone(&self.inbox)),
                Arc::clone(&self.session_capabilities),
                session.clone(),
                event,
                Arc::clone(&self.clock),
            )
            .await?;
        input_events::publish(&self.lock_inbox(), &self.hub, &session, sequence);
        self.agent_activity.send_replace(());
        if let Some(fence) = fence {
            let fence = native_mail::custody::NativeWakeFence::External(fence);
            let accepted = self
                .schedule_admitted(
                    principal,
                    session.clone(),
                    input.clone(),
                    sequence,
                    agent,
                    reservation,
                    Some(wake),
                    None,
                    Some(fence),
                )
                .map_err(refusal)?;
            accepted
                .await
                .map_err(|_| refusal("notice custody is unconfirmed; read back its original key"))?
                .map_err(refusal)?;
        }
        self.host_input_readback(&session, &input)
    }
}

/// Prepare peer writers through the same carry admission as any Session mutation.
pub(super) fn prepare_binding(
    application: &ServerApplication,
    session: &SessionId,
) -> Result<(), String> {
    if application.external_host {
        let superseded = application
            .lock_inbox()
            .native_notice_superseded(session)
            .map_err(|error| error.to_string())?;
        for peer in superseded {
            application.ensure_session_writer(&peer)?;
        }
    }
    Ok(())
}

/// Capability replacement establishes a new target; old notices keep their old fence.
pub(super) fn select_binding(
    application: &ServerApplication,
    inbox: &mut grapt_inbox::Inbox,
    session: &SessionId,
) -> Result<(), String> {
    if !application.external_host {
        return Ok(());
    }
    super::session_config::identity(inbox, session)?;
    let raw = grapt_instruction::InstructionService::entries(inbox.store(), session)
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
