//! Explicit host resume changes native eligibility, never admits replacement input.
use grapt_api::wire::{
    HostNoticeBindingDto, NativeMailResumeRequestDto, SessionPromptApplicationError,
};
use grapt_types::{ClockAuthority, SessionId};
use std::sync::Arc;

use crate::application::{read_projection, ServerApplication};
use crate::{host_registration::refusal, wire_dto::not_found};

impl ServerApplication {
    pub(crate) fn resume_host_native_mail(
        &self,
        session: &SessionId,
        request: NativeMailResumeRequestDto,
    ) -> Result<HostNoticeBindingDto, SessionPromptApplicationError> {
        self.get_record(session)
            .map_err(|_| SessionPromptApplicationError::SessionNotFound(not_found(session)))?;
        let service = self.host_service_identity()?;
        if serde_json::to_value(service).map_err(refusal)?
            != serde_json::to_value(request.service().get()).map_err(refusal)?
        {
            return Err(refusal("resume belongs to another service incarnation"));
        }
        self.ensure_session_writer(session).map_err(refusal)?;
        let event = self.mint_event().map_err(refusal)?;
        let custody = Arc::clone(&self.permissions.capabilities);
        let owner = session.clone();
        let hold = request.hold_id().get().as_inner().clone();
        let target = request.target_id().get().as_inner().clone();
        let binding = request.binding().get().as_str().to_owned();
        let created_ms = self.clock.now().as_millis();
        // Match capability replacement's Inbox-then-custody order: the writer
        // job holds the inbox, and custody is held only inside it.
        read_projection::blocking(|| {
            self.control_gateway().exclusive_blocking(move |inbox| {
                let custody = custody
                    .lock()
                    .map_err(|_| refusal("Session capability custody is unavailable"))?;
                if !custody.values.contains_key(&owner)
                    || !custody.native_principals.contains_key(&owner)
                {
                    return Err(refusal(
                        "Session requires an authenticated capability rebind",
                    ));
                }
                inbox
                    .resume_native_mail_target(grapt_session::inbox::NativeMailResume {
                        session: &owner,
                        hold: &hold,
                        target: &target,
                        binding: &binding,
                        event: &event,
                        created_ms,
                    })
                    .map_err(refusal)
            })
        })
        // The gateway's own words keep an unconfirmed release distinct.
        .map_err(refusal)??;
        // Release is not an execution claim. Existing keyed notice reconciliation
        // is the only path that requests a new external wake owner.
        self.host_notice_binding(session)
    }
}
