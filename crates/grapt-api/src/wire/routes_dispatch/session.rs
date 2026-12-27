//! Application dispatch for session lifecycle, turns, edits, and permissions.

use axum::http::StatusCode;
use axum::response::Response;

use crate::wire::routes::Endpoint;
use crate::wire::{
    ApplicationPort, PermissionRequest, SessionEditRequest, SessionRequest, SessionTurnRequest,
};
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
    request: SessionRequest,
) -> Response {
    match request {
        SessionRequest::List(query) => json_or(
            application.session_list(principal, query).await,
            Endpoint::SessionList.success_status(),
            session_list_error_response,
        ),
        SessionRequest::Active {
            include_provider_waiting,
        } => json_or(
            application
                .session_active(principal, include_provider_waiting)
                .await,
            Endpoint::SessionActive.success_status(),
            session_active_error_response,
        ),
        SessionRequest::Create { request, launch } => json_or(
            application.session_create(principal, request, launch).await,
            Endpoint::SessionCreate.success_status(),
            session_create_error_response,
        ),
        SessionRequest::Get(session_id) => json_or(
            application.session_get(principal, session_id).await,
            Endpoint::SessionGet.success_status(),
            session_lookup_error_response,
        ),
        SessionRequest::Delete {
            session_id,
            if_unmodified,
        } => empty_or(
            application
                .session_delete(principal, session_id, if_unmodified)
                .await,
            Endpoint::SessionDelete.success_status(),
            session_lookup_error_response,
        ),
        SessionRequest::SideQuestion {
            session_id,
            request,
        } => json_or(
            application
                .side_question(principal, session_id, request)
                .await,
            Endpoint::SideQuestion.success_status(),
            session_lookup_error_response,
        ),
        SessionRequest::Fork {
            session_id,
            request,
        } => json_or(
            application
                .session_fork(principal, session_id, request)
                .await,
            Endpoint::SessionFork.success_status(),
            session_lookup_error_response,
        ),
        SessionRequest::PendingList(session) => json_or(
            application.session_pending_list(principal, session).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
    }
}

pub(super) async fn execute_session_turns(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: SessionTurnRequest,
) -> Response {
    match request {
        SessionTurnRequest::Messages {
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
        SessionTurnRequest::Snapshot { session_id } => json_or(
            application.session_snapshot(principal, session_id).await,
            Endpoint::SessionSnapshot.success_status(),
            session_messages_error_response,
        ),
        SessionTurnRequest::Message {
            session_id,
            message_id,
        } => json_or(
            application
                .session_message(principal, session_id, message_id)
                .await,
            Endpoint::SessionMessage.success_status(),
            session_message_error_response,
        ),
        SessionTurnRequest::Prompt {
            session_id,
            request,
        } => json_or(
            application
                .session_prompt(principal, session_id, request)
                .await,
            Endpoint::SessionPrompt.success_status(),
            session_prompt_error_response,
        ),
        SessionTurnRequest::Interrupt {
            session_id,
            request,
        } => empty_or(
            application
                .session_interrupt(principal, session_id, request)
                .await,
            Endpoint::SessionInterrupt.success_status(),
            session_lookup_error_response,
        ),
    }
}

pub(super) async fn execute_session_edit(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: SessionEditRequest,
) -> Response {
    match request {
        SessionEditRequest::RewindPreview {
            session_id,
            request,
        } => json_or(
            application
                .session_rewind_preview(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_rewind_error_response,
        ),
        SessionEditRequest::Rewind {
            session_id,
            request,
        } => json_or(
            application
                .session_rewind(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_rewind_error_response,
        ),
        SessionEditRequest::Reconcile {
            session_id,
            request,
        } => json_or(
            application
                .session_reconcile(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_reconcile_error_response,
        ),
        SessionEditRequest::UndoPreview {
            session_id,
            request,
        } => json_or(
            application
                .session_undo_preview(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        SessionEditRequest::Undo {
            session_id,
            request,
        } => json_or(
            application
                .session_undo(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        SessionEditRequest::RedoPreview {
            session_id,
            request,
        } => json_or(
            application
                .session_redo_preview(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        SessionEditRequest::Redo {
            session_id,
            request,
        } => json_or(
            application
                .session_redo(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_undo_error_response,
        ),
        SessionEditRequest::Shell {
            session_id,
            request,
        } => empty_or(
            application
                .session_shell(principal, session_id, request)
                .await,
            Endpoint::SessionShell.success_status(),
            session_shell_error_response,
        ),
        SessionEditRequest::Compact {
            session_id,
            request,
        } => json_or(
            application
                .session_compact(principal, session_id, request)
                .await,
            Endpoint::SessionCompact.success_status(),
            session_compact_error_response,
        ),
    }
}

pub(super) async fn execute_permissions(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: PermissionRequest,
) -> Response {
    match request {
        PermissionRequest::SandboxGrantList(session) => json_or(
            application.sandbox_grant_list(principal, session).await,
            StatusCode::OK,
            permission_error_response,
        ),
        PermissionRequest::SandboxGrantRevoke { session, request } => json_or(
            application
                .sandbox_grant_revoke(principal, session, request)
                .await,
            StatusCode::OK,
            permission_error_response,
        ),
        PermissionRequest::SavedList(project) => json_or(
            application.permission_saved_list(principal, project).await,
            StatusCode::OK,
            permission_error_response,
        ),
        PermissionRequest::List(query) => json_or(
            application.permission_list(principal, query).await,
            Endpoint::PermissionList.success_status(),
            permission_error_response,
        ),
        PermissionRequest::SessionCreate {
            session_id,
            request,
        } => json_or(
            application
                .session_permission_create(principal, session_id, request)
                .await,
            Endpoint::SessionPermissionCreate.success_status(),
            permission_error_response,
        ),
        PermissionRequest::SessionList(session_id) => json_or(
            application
                .session_permission_list(principal, session_id)
                .await,
            Endpoint::SessionPermissionList.success_status(),
            permission_error_response,
        ),
        PermissionRequest::SessionGet {
            session_id,
            request_id,
        } => json_or(
            application
                .session_permission_get(principal, session_id, request_id)
                .await,
            Endpoint::SessionPermissionGet.success_status(),
            permission_error_response,
        ),
        PermissionRequest::SessionReply {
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
    }
}
