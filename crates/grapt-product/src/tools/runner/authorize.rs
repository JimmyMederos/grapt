//! Permission opening, governed executor construction, and authorization settlement.

use std::sync::{Arc, Mutex};

use grapt_extensions::mcp;
use grapt_runtime::{BoundedProgressSink, BoundedToolInput, BoxFuture, ToolCancellation};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::{
    IdAuthority, PermissionId, SessionId, ToolCallId, ToolFailureReason, ToolTerminalOutcome,
};

use crate::tools::{
    captured_failure, diagnostics, mcp_call, native_failure, needs_interactive_approver,
    permission_hooks, sandbox, EffectTarget, GovernedToolRunner, PendingDecision,
    PermissionToolRunner, PreparedEffect, ProjectToolExecutor, ToolAuthorizationError,
    ToolRunOptions, UnexecutedApprovals, SHELL_TOOL,
};

impl PermissionToolRunner {
    fn project_executor(
        &self,
        target: EffectTarget,
        tool: String,
        attempt: Option<grapt_types::PhysicalAttemptId>,
        options: ToolRunOptions,
        approvals: grapt_api::ApprovalWatch,
    ) -> ProjectToolExecutor {
        ProjectToolExecutor {
            observation: options.observation,
            pre_annotations: options.hook.notes,
            credential_environment: self.credential_environment.clone(),
            machine_output: options.machine_output,
            ephemeral: self.ephemeral,
            hooks: self.hooks.as_ref().map(Arc::clone),
            checkpoint_root: self.checkpoint_root.clone(),
            workers: Arc::clone(&self.workers),
            terminals: Arc::clone(&self.terminals),
            ids: Arc::clone(&self.ids),
            artifact_store: Arc::clone(&self.artifacts),
            gateway: self.gateway.clone(),
            sandbox_worktree_notices: self.sandbox_worktree_notices.clone(),
            mcp: Arc::clone(&self.mcp),
            plugins: Arc::clone(&self.plugins),
            plugin_generation: options
                .plugin_hooks
                .then(|| self.plugin_generation.as_ref().map(Arc::clone))
                .flatten(),
            session_capabilities: Arc::clone(&self.session_capabilities),
            location: self.location.clone(),
            root: self.root.clone(),
            target: Mutex::new(Some((target, diagnostics::Consent(self.policy.clone())))),
            child_seam: self.child_seam.clone(),
            parent: self.session.clone(),
            message: self.message.clone(),
            agent: self.agent.clone(),
            tool,
            principal: self.principal.clone(),
            forms: mcp::elicitation::FormProducer {
                gateway: self.gateway.clone(),
                ids: Arc::clone(&self.ids),
                clock: Arc::clone(&self.clock),
                events: mcp_call::session_events(
                    Arc::clone(&self.hub),
                    self.session.clone(),
                    self.hooks.clone(),
                ),
            },
            attempt,
            approvals,
            decision_waits: Arc::clone(&self.decision_waits),
            state_feedback: self.state_feedback.clone(),
        }
    }

    /// Mint the permission, watch its approvers and register the pending
    /// decision, in that order. A refusal is the early failure to return.
    fn open_permission(
        &self,
        call: &ToolCallId,
        prepared: &PreparedEffect,
        plan: permission_hooks::PermissionPlan,
        tool: &str,
        refused: Option<&sandbox::Receipt>,
    ) -> Result<PermissionRequest, BoxFuture<'static, ToolTerminalOutcome>> {
        let permission: PermissionId = match format!("per_{}", self.ids.mint().as_str()).parse() {
            Ok(permission) => permission,
            Err(_) => {
                return Err(self.early_failure(
                    tool,
                    ToolFailureReason::AuthorityUnavailable,
                    refusal_detail(refused, "tool permission identity was invalid"),
                ))
            }
        };
        let location = self.approval_location.clone();
        let approval_watch = if needs_interactive_approver(tool) {
            self.hub.watch_interactive_approvals(
                &self.principal,
                &self.session,
                &permission,
                location,
            )
        } else {
            self.hub
                .watch_approvals(&self.principal, &self.session, &permission, location)
        };
        let approvals = match approval_watch {
            Ok(watch) => watch,
            Err(error) => {
                return Err(self.early_failure(
                    tool,
                    ToolFailureReason::AuthorityUnavailable,
                    refusal_detail(refused, &error.to_string()),
                ))
            }
        };
        match self.begin(call, prepared, permission, plan) {
            Ok((pending, guard)) => Ok(PermissionRequest {
                approvals,
                pending,
                guard,
            }),
            Err(error) => {
                Err(self.early_failure(tool, error.reason, refusal_detail(refused, &error.detail)))
            }
        }
    }

    pub(super) fn authorize_prepared(
        &self,
        invocation: PreparedCall,
        mut options: ToolRunOptions,
        prepared: PreparedEffect,
        plan: permission_hooks::PermissionPlan,
    ) -> BoxFuture<'static, ToolTerminalOutcome> {
        let PreparedCall {
            attempt,
            call,
            tool,
            input,
        } = invocation;
        if let Some(observation) = &options.observation {
            observation.prepared(&prepared.target);
        }
        let refused = msys_refusal_receipt(&prepared.target);
        let PermissionRequest {
            approvals,
            pending,
            guard,
        } = match self.open_permission(&call, &prepared, plan, &tool, refused.as_ref()) {
            Ok(request) => request,
            Err(refusal) => return refusal,
        };
        let waiting_hooks = self.hooks.as_ref().map(Arc::clone);
        let hook_session = self.session.clone();
        let authorization_observation = options.observation.clone();
        let external = options.cancellation.take();
        let governed = GovernedToolRunner::new(
            Arc::new(self.project_executor(
                prepared.target,
                tool,
                attempt,
                options,
                approvals.clone(),
            )),
            Arc::clone(&self.artifacts),
        );
        let (progress, _drain) = BoundedProgressSink::channel();
        // A caller's signal stops the effect and awaits its cleanup. Without
        // one, the sender is held for the effect's lifetime so the channel
        // reads as open: an interrupt drops this future, and each effect's
        // drop guard is what cancels its external work.
        let (cancel, cancellation) = match external {
            Some(cancellation) => (None, cancellation),
            None => {
                let (cancel, cancellation) = ToolCancellation::channel();
                (Some(cancel), cancellation)
            }
        };
        let failure_artifacts = Arc::clone(&self.artifacts);
        let unexecuted_approvals = self.unexecuted_approvals.clone();
        Box::pin(async move {
            let _cancel = cancel;
            let waiting = pending.awaits_decision();
            if waiting {
                if let Err(reason) = announce_wait(waiting_hooks, &hook_session).await {
                    unexecuted_approvals.clear(&call);
                    return captured_failure(
                        &failure_artifacts,
                        ToolFailureReason::EffectFailed,
                        &refusal_detail(
                            refused.as_ref(),
                            &format!("permission wait hook failed; no effect ran: {reason}"),
                        ),
                    );
                }
            }
            let call_for_cleanup = call.clone();
            let stop = cancellation.clone();
            let unexecuted_for_dispatch = unexecuted_approvals.clone();
            // Clear pending-approval status inside consume_and_run BEFORE
            // entering governed.run_effect so any abort after dispatch fails
            // closed with EffectUnknown.
            let authorization = pending.consume_and_run(move |capability| {
                unexecuted_for_dispatch.clear(&call);
                if let Some(observation) = authorization_observation {
                    observation.authorized();
                }
                governed.run_effect(capability, call, input, progress, cancellation)
            });
            await_permission_and_settle(
                authorization,
                PermissionWait {
                    approvals,
                    waiting,
                    guard,
                    stop,
                },
                unexecuted_approvals,
                call_for_cleanup,
                failure_artifacts,
                refused,
            )
            .await
        })
    }
}

/// One tool call as its model made it, ready to ask for permission.
pub(super) struct PreparedCall {
    pub(super) attempt: Option<grapt_types::PhysicalAttemptId>,
    pub(super) call: ToolCallId,
    pub(super) tool: String,
    pub(super) input: BoundedToolInput,
}

/// A permission decision in progress, and what ends it without an answer.
struct PermissionWait {
    approvals: grapt_api::ApprovalWatch,
    waiting: bool,
    guard: PendingDecision,
    stop: ToolCancellation,
}

/// An opened permission request: its approver watch, the pending effect and
/// the decision guard that settles it.
struct PermissionRequest {
    approvals: grapt_api::ApprovalWatch,
    pending: grapt_permission::PendingToolEffect,
    guard: PendingDecision,
}

/// The pending receipt of a shell or terminal effect that names MSYS
/// executables; every refusal before dispatch carries it.
fn msys_refusal_receipt(target: &EffectTarget) -> Option<sandbox::Receipt> {
    match target {
        EffectTarget::Shell { environment, .. } if !environment.msys_executables().is_empty() => {
            Some(environment.pending_receipt())
        }
        EffectTarget::TerminalExec(spec) if !spec.environment.msys_executables().is_empty() => {
            Some(spec.environment.pending_receipt())
        }
        _ => None,
    }
}

/// Fire the waiting-for-input hook, when hooks are configured.
async fn announce_wait(
    hooks: Option<Arc<crate::hooks::HookRuntime>>,
    session: &SessionId,
) -> Result<(), crate::hooks::HookDispatchError> {
    match hooks {
        Some(hooks) => hooks
            .dispatch(
                crate::hooks::Event::WaitingForInput,
                session,
                None,
                None,
                None,
            )
            .await
            .map(drop),
        None => Ok(()),
    }
}

async fn await_permission_and_settle<F>(
    authorization: F,
    wait: PermissionWait,
    unexecuted_approvals: UnexecutedApprovals,
    call: ToolCallId,
    failure_artifacts: Arc<FilesystemArtifactStore>,
    refused: Option<sandbox::Receipt>,
) -> ToolTerminalOutcome
where
    F: std::future::Future<
        Output = Result<BoxFuture<'static, ToolTerminalOutcome>, ToolAuthorizationError>,
    >,
{
    let PermissionWait {
        mut approvals,
        waiting,
        mut guard,
        stop,
    } = wait;
    tokio::pin!(authorization);
    let authorized = tokio::select! {
        biased;
        authorized = &mut authorization => authorized,
        availability = approvals.unavailable(), if waiting => {
            match guard.cancel(grapt_permission::CancelReason::ApprovalUnavailable) {
                Ok(false) => authorization.await, // An already-committed reply wins.
                Ok(true) => {
                    unexecuted_approvals.clear(&call);
                    let (reason, detail) = if availability.is_ok() {
                        (ToolFailureReason::ApprovalUnavailable,
                         "approval connection lost: no matching approver remains; no effect ran")
                    } else {
                        (ToolFailureReason::AuthorityUnavailable,
                         "approval availability could not be read; no effect ran")
                    };
                    return captured_failure(&failure_artifacts, reason,
                        &refusal_detail(refused.as_ref(), detail));
                }
                Err(error) => {
                    unexecuted_approvals.clear(&call);
                    return captured_failure(&failure_artifacts, ToolFailureReason::AuthorityUnavailable,
                        &refusal_detail(refused.as_ref(), &format!("approval unavailable; pending permission settlement failed: {error}; no effect ran")));
                }
            }
        }
        // A stop while the ask is open cancels the ask; nothing ran.
        by = stop_signal(stop), if waiting => {
            match guard.cancel(grapt_permission::CancelReason::Interrupted) {
                Ok(false) => authorization.await, // An already-committed reply wins.
                Ok(true) => {
                    unexecuted_approvals.clear(&call);
                    return ToolTerminalOutcome::Cancelled { by };
                }
                Err(error) => {
                    unexecuted_approvals.clear(&call);
                    return captured_failure(&failure_artifacts, ToolFailureReason::AuthorityUnavailable,
                        &refusal_detail(refused.as_ref(), &format!("stopped while waiting for permission; pending permission settlement failed: {error}; no effect ran")));
                }
            }
        }
    };
    // Remove on every non-aborted settlement path (including denial/rejection).
    unexecuted_approvals.clear(&call);
    guard.finish();
    drop(approvals);
    settle_authorized_effect(authorized, &failure_artifacts, refused.as_ref()).await
}

/// Resolves once `stop` is fired; never, if its sender goes away unfired.
async fn stop_signal(mut stop: ToolCancellation) -> grapt_types::InterruptionSource {
    loop {
        if let Some(by) = stop.cancelled_by() {
            return by;
        }
        if stop.changed().await.is_none() && stop.cancelled_by().is_none() {
            return std::future::pending().await;
        }
    }
}

pub(in crate::tools) async fn settle_authorized_effect(
    authorized: Result<BoxFuture<'static, ToolTerminalOutcome>, ToolAuthorizationError>,
    artifacts: &FilesystemArtifactStore,
    refused: Option<&sandbox::Receipt>,
) -> ToolTerminalOutcome {
    match authorized {
        Ok(effect) => effect.await,
        Err(ToolAuthorizationError::ApprovalUnavailable(_)) => captured_failure(
            artifacts, ToolFailureReason::ApprovalUnavailable,
            &refusal_detail(refused, "approval unavailable (headless): no matching approver is attached; no effect ran"),
        ),
        Err(ToolAuthorizationError::Rejected(_)) => captured_failure(
            artifacts,
            ToolFailureReason::AuthorityUnavailable,
            &refusal_detail(refused, "the permission request was rejected; do not repeat the call unless the decision changes"),
        ),
        Err(error) => captured_failure(
            artifacts,
            ToolFailureReason::AuthorityUnavailable,
            &refusal_detail(refused, &format!("tool authorization failed: {error}")),
        ),
    }
}

pub(in crate::tools) fn refusal_detail(receipt: Option<&sandbox::Receipt>, detail: &str) -> String {
    receipt.map_or_else(
        || detail.to_owned(),
        |receipt| native_failure::format(SHELL_TOOL, false, &receipt.error(detail), &[]),
    )
}
