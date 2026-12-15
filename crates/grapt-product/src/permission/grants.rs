//! Resource consent uses the permission owner; process cleanup uses its existing registry.
use super::*;
use grapt_api::wire::{
    SandboxGrantDto, SandboxGrantListResponseDto, SandboxGrantRevokeResponseDto,
    SandboxGrantScopeDto,
};
use grapt_permission::{
    PermissionRevokeRuleCommand, PermissionRuleWithdrawal, SavedPermissionRule,
    SANDBOX_WRITE_ACTION,
};

fn failure(error: impl std::fmt::Display) -> PermissionApplicationError {
    PermissionApplicationError::InvalidRequest(invalid(error))
}

pub(crate) fn list(
    application: &ServerApplication,
    session: SessionId,
) -> ApplicationFuture<SandboxGrantListResponseDto, PermissionApplicationError> {
    application.read_projection(
        move |read| list_on(read.app(), read.inbox().store(), &session),
        |_| unavailable(),
    )
}

fn list_on(
    application: &ServerApplication,
    store: &grapt_store::EventStore,
    session: &SessionId,
) -> Result<SandboxGrantListResponseDto, PermissionApplicationError> {
    let record = session_record(store, session)?;
    let mut data = Vec::new();
    {
        let permissions = application.lock_permissions();
        for resource in permissions
            .session_rule_resources(session, SANDBOX_WRITE_ACTION)
            .map_err(failure)?
        {
            data.push(json!({"scope":"session","resource":resource}));
        }
        for resource in
            PermissionHttpState::saved_rule_resources(store, &record.project, SANDBOX_WRITE_ACTION)
                .map_err(failure)?
        {
            data.push(json!({"scope":"project","resource":resource}));
        }
    }
    for grant in application
        .executor
        .running_write_grants(session)
        .map_err(failure)?
    {
        data.push(
            json!({"scope":"run","resource":grant.resource,"operation":grant.operation.as_str()}),
        );
    }
    if data.len() > grapt_api::wire::MAX_SANDBOX_GRANTS {
        return Err(failure("Sandbox grant list exceeds its bound"));
    }
    decode(json!({"data":data})).map_err(failure)
}

pub(crate) fn revoke(
    application: &ServerApplication,
    principal: SealedPrincipal,
    session: SessionId,
    request: SandboxGrantDto,
) -> ApplicationFuture<SandboxGrantRevokeResponseDto, PermissionApplicationError> {
    let application = application.clone();
    Box::pin(async move {
        let scope = *request.scope().get();
        let resource = request.resource().get().as_str();
        let operation = request
            .operation()
            .as_present()
            .map(|id| id.as_inner().clone());
        if resource.is_empty()
            || resource.len() > 8192
            || resource.contains('\0')
            || (scope == SandboxGrantScopeDto::Run) != operation.is_some()
        {
            return Err(failure(
                "Revoke needs an exact resource and an operation only for run scope",
            ));
        }
        let app = application.clone();
        let target = session.clone();
        tokio::task::spawn_blocking(move || {
            let session = target.clone();
            app.inbox_gateway()
                .exclusive_blocking(move |inbox| session_record(inbox.store(), &session))
                .map_err(|error| {
                    crate::diagnostics::report(format!("permission grant lookup failed: {error}"));
                    unavailable()
                })??;
            app.ensure_session_writer(&target).map_err(failure)
        })
        .await
        .map_err(|error| {
            crate::diagnostics::report(format!("permission grant preflight task failed: {error}"));
            unavailable()
        })??;
        let grant_app = application.clone();
        let grant_session = session.clone();
        let grant_resource = resource.to_owned();
        let (project, withdrawal) = write(&application.inbox_gateway(), move |inbox| {
            let project = session_record(inbox.store(), &grant_session)?.project;
            let withdrawal = withdraw(
                &grant_app,
                inbox,
                &principal,
                &grant_session,
                &project,
                scope,
                &grant_resource,
            );
            Ok((project, withdrawal))
        })
        .await?;
        let cleanup = application
            .executor
            .revoke_write_grant(
                &project,
                (scope != SandboxGrantScopeDto::Project).then_some(&session),
                resource,
                operation.as_ref(),
            )
            .await
            .map_err(failure);
        let pending = withdrawal?;
        cleanup?;
        decode(json!({"state":if pending {"pending"} else {"complete"},
            "message":if pending {"Withdrawal is pending; consent may remain active. Continue revocation."}
                else {"Consent withdrawn; affected commands stopped."}})).map_err(failure)
    })
}

/// Withdraw the stored consent and cancel the pending asks it would have
/// answered. Returns whether more withdrawal work remains.
fn withdraw(
    application: &ServerApplication,
    inbox: &mut grapt_session::inbox::LentInbox<'_>,
    principal: &SealedPrincipal,
    session: &SessionId,
    project: &grapt_types::ProjectId,
    scope: SandboxGrantScopeDto,
    resource: &str,
) -> Result<bool, PermissionApplicationError> {
    let owner = permission_owner(principal);
    let mut permissions = application.lock_permissions();
    let mut more = false;
    match scope {
        SandboxGrantScopeDto::Session => {
            permissions.revoke_session_rule(session, SANDBOX_WRITE_ACTION, resource)
        }
        SandboxGrantScopeDto::Project => {
            let event = application.mint_event().map_err(failure)?;
            let rule = SavedPermissionRule {
                project: project.clone(),
                action: SANDBOX_WRITE_ACTION.into(),
                resource: resource.into(),
            };
            let withdrawal = permissions
                .revoke_saved_rule(
                    inbox.store_mut(),
                    PermissionRevokeRuleCommand {
                        owner: permission_owner(principal),
                        session,
                        rule: &rule,
                        event: &event,
                        created_ms: application.clock.now().as_millis(),
                    },
                )
                .map_err(failure)?;
            more = withdrawal == PermissionRuleWithdrawal::Pending;
            if withdrawal != PermissionRuleWithdrawal::Absent {
                crate::application::input_events::publish_id(
                    inbox,
                    &application.hub,
                    session,
                    &event,
                );
            }
        }
        SandboxGrantScopeDto::Run => {}
    }
    let asks = permissions
        .pending_sandbox_grants(
            inbox.store(),
            &owner,
            project,
            (scope != SandboxGrantScopeDto::Project).then_some(session),
            resource,
        )
        .map_err(failure)?;
    more |= asks.len() == 128;
    for (permission, held_session) in asks {
        let event = application.mint_event().map_err(failure)?;
        if let Some(cancelled) = permissions
            .cancel_tool(
                inbox.store_mut(),
                &owner,
                &held_session,
                &permission,
                &event,
                application.clock.now().as_millis(),
            )
            .map_err(failure)?
        {
            application.permissions.cancel_tool_permission(cancelled);
            crate::application::input_events::publish_id(
                inbox,
                &application.hub,
                &held_session,
                &event,
            );
        }
    }
    Ok(more)
}
