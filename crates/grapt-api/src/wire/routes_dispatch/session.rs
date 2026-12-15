//! Application dispatch for session lifecycle, messages, history, and permissions.

use axum::http::StatusCode;
use axum::response::Response;

use crate::wire::routes::Endpoint;
use crate::wire::{ApplicationPort, ApplicationRequest};
use crate::SealedPrincipal;

use super::errors::{
    permission_error_response, session_active_error_response, session_compact_error_response,
    session_create_error_response, session_list_error_response, session_lookup_error_response,
    session_message_error_response, session_messages_error_response, session_prompt_error_response,
    session_reconcile_error_response, session_rewind_error_response, session_shell_error_response,
    session_undo_error_response,
};
use super::{empty_or, json_or};

pub(super) async fn execute_session_lifecycle(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionList(query) => json_or(
            application.session_list(principal, query).await,
            Endpoint::SessionList.success_status(),
            session_list_error_response,
        ),
        ApplicationRequest::SessionActive => json_or(
            application.session_active(principal).await,
            Endpoint::SessionActive.success_status(),
            session_active_error_response,
        ),
        ApplicationRequest::SessionCreate { request, launch } => json_or(
            application.session_create(principal, request, launch).await,
            Endpoint::SessionCreate.success_status(),
            session_create_error_response,
        ),
        ApplicationRequest::SessionGet(session_id) => json_or(
            application.session_get(principal, session_id).await,
            Endpoint::SessionGet.success_status(),
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionDelete(session_id) => empty_or(
            application.session_delete(principal, session_id).await,
            Endpoint::SessionDelete.success_status(),
            session_lookup_error_response,
        ),
        ApplicationRequest::SideQuestion {
            session_id,
            request,
        } => json_or(
            application
                .side_question(principal, session_id, request)
                .await,
            Endpoint::SideQuestion.success_status(),
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionFork {
            session_id,
            request,
        } => json_or(
            application
                .session_fork(principal, session_id, request)
                .await,
            Endpoint::SessionFork.success_status(),
            session_lookup_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

pub(super) async fn execute_session_messages(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionMessages {
            session_id,
            query,
            view,
        } => json_or(
            application
                .session_messages(principal, session_id, query, view)
                .await,
            Endpoint::SessionMessages.success_status(),
            session_messages_error_response,
        ),
        ApplicationRequest::SessionSnapshot { session_id } => json_or(
            application.session_snapshot(principal, session_id).await,
            Endpoint::SessionSnapshot.success_status(),
            session_messages_error_response,
        ),
        ApplicationRequest::SessionMessage {
            session_id,
            message_id,
        } => json_or(
            application
                .session_message(principal, session_id, message_id)
                .await,
            Endpoint::SessionMessage.success_status(),
            session_message_error_response,
        ),
        ApplicationRequest::SessionPrompt {
            session_id,
            request,
        } => json_or(
            application
                .session_prompt(principal, session_id, request)
                .await,
            Endpoint::SessionPrompt.success_status(),
            session_prompt_error_response,
        ),
        ApplicationRequest::SessionInterrupt {
            session_id,
            request,
        } => empty_or(
            application
                .session_interrupt(principal, session_id, request)
                .await,
            Endpoint::SessionInterrupt.success_status(),
            session_lookup_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

pub(super) async fn execute_session_history(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionRewindPreview {
            session_id,
            request,
        } => json_or(
            application
                .session_rewind_preview(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_rewind_error_response,
        ),
        ApplicationRequest::SessionRewind {
            session_id,
            request,
        } => json_or(
            application
                .session_rewind(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_rewind_error_response,
        ),
        ApplicationRequest::SessionReconcile {
            session_id,
            request,
        } => json_or(
            application
                .session_reconcile(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_reconcile_error_response,
        ),
        ApplicationRequest::SessionUndoPreview {
            session_id,
            request,
        } => json_or(
            application
                .session_undo_preview(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        ApplicationRequest::SessionUndo {
            session_id,
            request,
        } => json_or(
            application
                .session_undo(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        ApplicationRequest::SessionRedoPreview {
            session_id,
            request,
        } => json_or(
            application
                .session_redo_preview(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        ApplicationRequest::SessionRedo {
            session_id,
            request,
        } => json_or(
            application
                .session_redo(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        ApplicationRequest::SessionShell {
            session_id,
            request,
        } => empty_or(
            application
                .session_shell(principal, session_id, request)
                .await,
            Endpoint::SessionShell.success_status(),
            session_shell_error_response,
        ),
        ApplicationRequest::SessionCompact {
            session_id,
            request,
        } => json_or(
            application
                .session_compact(principal, session_id, request)
                .await,
            Endpoint::SessionCompact.success_status(),
            session_compact_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

pub(super) async fn execute_permissions(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SandboxGrantList(session) => json_or(
            application.sandbox_grant_list(principal, session).await,
            StatusCode::OK,
            permission_error_response,
        ),
        ApplicationRequest::SandboxGrantRevoke { session, request } => json_or(
            application
                .sandbox_grant_revoke(principal, session, request)
                .await,
            StatusCode::OK,
            permission_error_response,
        ),
        ApplicationRequest::PermissionSavedList(project) => json_or(
            application.permission_saved_list(principal, project).await,
            StatusCode::OK,
            permission_error_response,
        ),
        ApplicationRequest::PermissionList(query) => json_or(
            application.permission_list(principal, query).await,
            Endpoint::PermissionList.success_status(),
            permission_error_response,
        ),
        ApplicationRequest::SessionPermissionCreate {
            session_id,
            request,
        } => json_or(
            application
                .session_permission_create(principal, session_id, request)
                .await,
            Endpoint::SessionPermissionCreate.success_status(),
            permission_error_response,
        ),
        ApplicationRequest::SessionPermissionList(session_id) => json_or(
            application
                .session_permission_list(principal, session_id)
                .await,
            Endpoint::SessionPermissionList.success_status(),
            permission_error_response,
        ),
        ApplicationRequest::SessionPermissionGet {
            session_id,
            request_id,
        } => json_or(
            application
                .session_permission_get(principal, session_id, request_id)
                .await,
            Endpoint::SessionPermissionGet.success_status(),
            permission_error_response,
        ),
        ApplicationRequest::SessionPermissionReply {
            session_id,
            request_id,
            request,
        } => empty_or(
            application
                .session_permission_reply(principal, session_id, request_id, request)
                .await,
            Endpoint::SessionPermissionReply.success_status(),
            permission_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}
