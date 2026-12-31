//! Permission request creation and pending decision cancellation guards.

use std::sync::{Arc, Mutex};

use grapt_api::{DogfoodEventHub, SealedPrincipal};
use grapt_permission::{PermissionHttpSource, PermissionHttpState, ToolPermissionAuthority};
use grapt_session::inbox::InboxGateway;
use grapt_store::SystemClock;
use grapt_types::{
    ClockAuthority, EventId, PermissionId, SessionId, ToolCallId, ToolFailureReason,
};

use super::{
    decision_wait, lock, permission_hooks, PermissionStartFailure, PermissionToolRunner,
    PreparedEffect,
};

/// Name the refusal in the words the Session's preset uses for it.
fn permission_start_failure(
    error: grapt_permission::PermissionHttpError,
    preset: grapt_permission::preset::Preset,
) -> PermissionStartFailure {
    let reason = if matches!(
        error,
        grapt_permission::PermissionHttpError::ApprovalUnavailable
    ) {
        ToolFailureReason::ApprovalUnavailable
    } else if matches!(
        error,
        grapt_permission::PermissionHttpError::Denied { layer: "plan", .. }
    ) {
        ToolFailureReason::PlanMode
    } else {
        ToolFailureReason::AuthorityUnavailable
    };
    PermissionStartFailure {
        reason,
        detail: crate::permission_preset::refusal(error, preset),
    }
}

impl PermissionToolRunner {
    /// Ask the permission authority about one prepared call. A call this
    /// Session's preset denies is refused in its own words, never asked.
    pub(super) fn begin(
        &self,
        call: &ToolCallId,
        prepared: &PreparedEffect,
        permission: PermissionId,
        plan: permission_hooks::PermissionPlan,
    ) -> Result<(grapt_permission::PendingToolEffect, PendingDecision), PermissionStartFailure>
    {
        let event = self
            .store
            .mint_event_id()
            .map_err(|_| "tool permission event identity was invalid".to_owned())?;
        let cancellation_event: EventId = self
            .store
            .mint_event_id()
            .map_err(|_| "tool cancellation event identity was invalid".to_owned())?;
        let source = PermissionHttpSource::Tool {
            message_id: self.scope.message.as_str().to_owned(),
            call_id: call.as_str().to_owned(),
        };
        let owner_input = self.approvals.attribution().owner.input;
        let action = prepared.action.clone();
        let capability = prepared.capability.clone();
        let runner = self.clone();
        let request = permission.clone();
        let pending = crate::application::read_projection::blocking(|| {
            self.store.gateway.exclusive_blocking(move |inbox| {
                let after_rejection = permission_hooks::turn_has_rejection(
                    inbox.store(),
                    &runner.scope.session,
                    owner_input.as_ref(),
                    &action,
                    &plan.checks,
                    plan.typed_input,
                )
                .map_err(|error| error.to_string())?;
                let mut permissions = lock(&runner.approvals.permissions);
                let owner = crate::permission_view::permission_owner(&runner.scope.principal);
                let pending = runner
                    .hub
                    .with_permission_approval(
                        &runner.scope.principal,
                        &runner.scope.session,
                        &request,
                        |attached| {
                            permissions.begin_tool(
                                inbox.store_mut(),
                                &runner.approvals.authority,
                                capability,
                                &owner,
                                &event,
                                &request,
                                &runner.scope.session,
                                &runner.scope.agent,
                                &plan.layers,
                                &runner.project,
                                &action,
                                &plan.resources,
                                Some(&plan.save),
                                plan.metadata.as_ref(),
                                Some(&source),
                                runner.clock.now().as_millis(),
                                plan.consequences.as_deref(),
                                attached == Some(true),
                                after_rejection,
                                Some(&plan.shell),
                            )
                        },
                    )
                    .map_err(|error| error.to_string())?
                    .map_err(|error| {
                        permission_start_failure(error, runner.approvals.policy.preset)
                    })?;
                crate::application::input_events::publish_id(
                    inbox,
                    &runner.hub,
                    &runner.scope.session,
                    &event,
                );
                Ok::<_, PermissionStartFailure>(pending)
            })
        })
        .map_err(|error| error.to_string())??;
        let mut guard = PendingDecision {
            permission,
            session: self.scope.session.clone(),
            principal: self.scope.principal.clone(),
            event: cancellation_event,
            permissions: Arc::clone(&self.approvals.permissions),
            authority: Arc::clone(&self.approvals.authority),
            gateway: self.store.gateway.clone(),
            clock: Arc::clone(&self.clock),
            hub: Arc::clone(&self.hub),
            wait: None,
            armed: pending.awaits_decision(),
        };
        if guard.armed {
            self.approvals.unexecuted.mark_pending(call);
            guard.wait = Some(
                decision_wait::DecisionWait::begin(
                    &self.decision_waits,
                    crate::human_input::Kind::Permission,
                )
                .map_err(|error| error.to_string())?
                .with_feedback(self.state_feedback.clone()),
            );
        }
        Ok((pending, guard))
    }
}

pub(super) struct PendingDecision {
    permission: PermissionId,
    session: SessionId,
    principal: SealedPrincipal,
    event: EventId,
    permissions: Arc<Mutex<PermissionHttpState>>,
    authority: Arc<ToolPermissionAuthority>,
    gateway: InboxGateway,
    clock: Arc<SystemClock>,
    hub: Arc<DogfoodEventHub>,
    wait: Option<decision_wait::DecisionWait>,
    armed: bool,
}

impl PendingDecision {
    pub(super) fn finish(&mut self) {
        self.armed = false;
        self.release_wait();
    }
    fn release_wait(&mut self) {
        self.wait = None;
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CancelPermissionError {
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Permission(#[from] grapt_permission::PermissionHttpError),
}

impl PendingDecision {
    pub(super) fn cancel(
        &mut self,
        reason: grapt_permission::CancelReason,
    ) -> Result<bool, CancelPermissionError> {
        let principal = self.principal.clone();
        let session = self.session.clone();
        let permission = self.permission.clone();
        let event = self.event.clone();
        let permissions = Arc::clone(&self.permissions);
        let authority = Arc::clone(&self.authority);
        let hub = Arc::clone(&self.hub);
        let now = self.clock.now().as_millis();
        let cancelled = crate::application::read_projection::blocking(|| {
            self.gateway.exclusive_blocking(move |inbox| {
                let owner = crate::permission_view::permission_owner(&principal);
                let committed = lock(&permissions).cancel_tool_because(
                    inbox.store_mut(),
                    &owner,
                    &session,
                    &permission,
                    &event,
                    now,
                    reason,
                )?;
                if let Some(committed) = committed {
                    authority.cancel(committed);
                    crate::application::input_events::publish_id(inbox, &hub, &session, &event);
                    return Ok(true);
                }
                Ok::<_, grapt_permission::PermissionHttpError>(false)
            })
        })??;
        self.finish();
        Ok(cancelled)
    }
}

impl Drop for PendingDecision {
    fn drop(&mut self) {
        if self.armed {
            if let Err(error) = self.cancel(grapt_permission::CancelReason::Interrupted) {
                crate::diagnostics::report(format!(
                    "permission cancellation failed for {} in {}: {error}",
                    self.permission, self.session
                ));
                self.hub.invalidate_session_because(
                    &self.session,
                    "permission cancellation could not be projected",
                );
            }
        }
        self.release_wait();
    }
}
