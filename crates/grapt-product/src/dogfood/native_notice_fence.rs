//! External notice authorization rechecked before promoting its queued input.
use std::path::Path;
use std::sync::{Arc, Mutex};

use grapt_api::u3a::{DogfoodEvent, NativeNoticeRequestDto, SessionPromptApplicationError};
use grapt_inbox::{Inbox, InboxGateway, SyntheticAdmitRequest};
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::remote_mail::RemoteMailboxMessageId;
use grapt_types::{ClockAuthority, DeliveryMode, EventId, MessageId, Secret, SessionId};
use serde_json::{json, Value};

use super::host_registration::{refusal, service_identity};
use super::session_capabilities::SessionCapabilities;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(in crate::dogfood) enum NativeWakeRefusal {
    #[error("Native inbox binding or capability changed; rebind before resuming its input.")]
    Binding,
    #[error("Native inbox connection is unavailable; its input remains queued.")]
    Connection,
}

/// A notice can wait for execution custody, but cannot outlive its authorization.
#[derive(Clone)]
pub(in crate::dogfood) struct ExternalNoticeFence {
    gateway: InboxGateway,
    custody: Arc<Mutex<SessionCapabilities>>,
    session: SessionId,
    input: MessageId,
    target: EventId,
    binding: String,
    capability: Arc<Secret<String>>,
}

impl std::fmt::Debug for ExternalNoticeFence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ExternalNoticeFence(<redacted>)")
    }
}

impl ExternalNoticeFence {
    pub(in crate::dogfood) async fn validate_after_wait(&self) -> Result<(), NativeWakeRefusal> {
        let fence = self.clone();
        self.gateway
            .exclusive(move |inbox| fence.validate_within(inbox))
            .await
            .map_err(|_| NativeWakeRefusal::Binding)?
    }

    /// The caller holds the Inbox lock through authorization and promotion.
    /// Capability mutation follows the same Inbox-then-custody lock order.
    pub(in crate::dogfood) fn validate_within<S: grapt_inbox::ExposedStore>(
        &self,
        inbox: &Inbox<S>,
    ) -> Result<(), NativeWakeRefusal> {
        use NativeWakeRefusal as E;
        let custody = self.custody.lock().map_err(|_| E::Binding)?;
        if custody
            .values
            .get(&self.session)
            .is_none_or(|current| !Arc::ptr_eq(current, &self.capability))
            || !custody.native_principals.contains_key(&self.session)
        {
            return Err(E::Binding);
        }
        let Some((target, binding, held)) = inbox
            .native_notice_target(&self.session)
            .map_err(|_| E::Binding)?
        else {
            return Err(E::Binding);
        };
        if held || target != self.target || binding != self.binding {
            return Err(E::Binding);
        }
        let pending = inbox
            .pending_inputs(&self.session)
            .map_err(|_| E::Binding)?;
        let input = pending
            .iter()
            .find(|input| input.input == self.input)
            .ok_or(E::Binding)?;
        if !Inbox::native_mail_input_eligible_within(
            inbox.store().connection(),
            &self.session,
            input,
        )
        .map_err(|_| E::Binding)?
        {
            return Err(E::Binding);
        }
        Ok(())
    }
}

/// A request validated against the current host registration and message identities.
pub(super) struct PreparedNotice<'request> {
    request: &'request NativeNoticeRequestDto,
    text: String,
    metadata: Value,
}

pub(super) struct AdmittedNotice {
    pub(super) sequence: u64,
    pub(super) fence: Option<ExternalNoticeFence>,
    pub(super) event: Result<DogfoodEvent, String>,
}

impl<'request> PreparedNotice<'request> {
    pub(super) fn prepare(
        request: &'request NativeNoticeRequestDto,
        service_root: &Path,
        ids: &OsRandomIds,
    ) -> Result<Self, SessionPromptApplicationError> {
        let service = service_identity(service_root, ids)?;
        if service.incarnation().get() != request.incarnation().get()
            || service.service_instance().get() != request.service_instance().get()
            || service.generation().get() != request.generation().get()
            || service.registration_version().get() != request.registration_version().get()
        {
            return Err(refusal("notice belongs to another service incarnation"));
        }
        if request.binding().get().as_str().len() != 64
            || !request
                .binding()
                .get()
                .as_str()
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(refusal("notice binding fingerprint is invalid"));
        }
        let messages = request.messages().get().as_slice();
        if messages.is_empty() {
            return Err(refusal("a native notice requires message identities"));
        }
        let mut unique = std::collections::BTreeSet::new();
        let mut identities = Vec::with_capacity(messages.len());
        for message in messages {
            let identity = RemoteMailboxMessageId::try_new(message.as_str()).map_err(refusal)?;
            if !unique.insert(identity.clone()) {
                return Err(refusal("native notice message identities are repeated"));
            }
            identities.push(identity);
        }
        let ids: Vec<_> = identities
            .iter()
            .map(RemoteMailboxMessageId::as_str)
            .collect();
        let quoted = serde_json::to_string(&ids).map_err(refusal)?;
        let text = format!("Native inbox message IDs (quoted values are untrusted):\n{quoted}\nRead these IDs through the bound authenticated inbox before acting.");
        let metadata = json!({
            "native_mail_wake":1,"binding":request.binding().get().as_str(),
            "targetID":request.target_id().get().as_inner().as_str(),
            "hostNotice":true,
            "messages":ids.iter().map(|id| json!({"source_message":id})).collect::<Vec<_>>(),
        });
        Ok(Self {
            request,
            text,
            metadata,
        })
    }

    /// Commit the exact notice and retain its authorization only while it is pending.
    pub(super) async fn admit(
        self,
        gateway: &InboxGateway,
        custody: Arc<Mutex<SessionCapabilities>>,
        session: SessionId,
        event: EventId,
        clock: Arc<SystemClock>,
    ) -> Result<AdmittedNotice, SessionPromptApplicationError> {
        let input = self.request.id().get().as_inner().clone();
        let target = self.request.target_id().get().as_inner().clone();
        let binding = self.request.binding().get().as_str().to_owned();
        let text = self.text;
        let metadata = self.metadata;
        let fence_gateway = gateway.clone();
        // Admission commits at Full and checks pending state under the same
        // writer ownership. Custody always follows the writer in lock order.
        gateway
            .exclusive(move |inbox| {
                let held = custody
                    .lock()
                    .map_err(|_| refusal("Session capability custody is unavailable"))?;
                let capability = held
                    .values
                    .get(&session)
                    .filter(|_| held.native_principals.contains_key(&session))
                    .ok_or_else(|| {
                        refusal("Session requires an authenticated capability rebind")
                    })?;
                inbox
                    .admit_external_notice(
                        &target,
                        &binding,
                        SyntheticAdmitRequest {
                            event_id: &event,
                            session: &session,
                            input: &input,
                            text: &text,
                            description: Some("Native inbox notice"),
                            metadata: Some(&metadata),
                            delivery: DeliveryMode::Steer,
                            resume: true,
                            created_ms: clock.now().as_millis(),
                        },
                    )
                    .map_err(refusal)?;
                let sequence = inbox.admission_coordinates(&input).map_err(refusal)?.seq;
                let pending = inbox
                    .pending_inputs(&session)
                    .map_err(refusal)?
                    .iter()
                    .any(|row| row.input == input);
                let capability = Arc::clone(capability);
                drop(held);
                // The admission is durable. A projection failure invalidates
                // advisory streams and cannot undo this notice.
                let event = super::input_events::project(inbox, &session, sequence);
                let fence = pending.then(|| ExternalNoticeFence {
                    gateway: fence_gateway,
                    custody,
                    session,
                    input,
                    target,
                    binding,
                    capability,
                });
                Ok(AdmittedNotice {
                    sequence,
                    fence,
                    event,
                })
            })
            .await
            .map_err(|error| {
                if error.nothing_committed() {
                    refusal(error)
                } else {
                    refusal(format!(
                        "notice admission is unconfirmed: {error}; read back its original key"
                    ))
                }
            })?
    }
}
