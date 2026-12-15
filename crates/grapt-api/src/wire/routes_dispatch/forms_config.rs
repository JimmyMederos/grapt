//! Application dispatch for forms, host control, session configuration, and instructions.

use axum::http::StatusCode;
use axum::response::Response;

use crate::wire::{ApplicationPort, ApplicationRequest};
use crate::SealedPrincipal;

use super::errors::{
    form_cancel_error_response, form_create_error_response, form_lookup_error_response,
    form_reply_error_response, session_lookup_error_response, session_prompt_error_response,
};
use super::{empty_or, json_or};

pub(super) async fn execute_global_forms(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::HostControl(request) => json_or(
            application.host_control(principal, request).await,
            StatusCode::OK,
            session_prompt_error_response,
        ),
        ApplicationRequest::GlobalFormGet { form_id, query } => json_or(
            application.global_form_get(principal, form_id, query).await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        ApplicationRequest::GlobalFormState { form_id, query } => json_or(
            application
                .global_form_state(principal, form_id, query)
                .await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        ApplicationRequest::GlobalFormReply {
            form_id,
            query,
            request,
        } => empty_or(
            application
                .global_form_reply(principal, form_id, query, request)
                .await,
            StatusCode::NO_CONTENT,
            form_reply_error_response,
        ),
        ApplicationRequest::GlobalFormCancel { form_id, query } => empty_or(
            application
                .global_form_cancel(principal, form_id, query)
                .await,
            StatusCode::NO_CONTENT,
            form_cancel_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

pub(super) async fn execute_session_forms(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionFormList(session) => json_or(
            application.session_form_list(principal, session).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionFormCreate {
            session_id,
            request,
        } => json_or(
            application
                .session_form_create(principal, session_id, request)
                .await,
            StatusCode::OK,
            form_create_error_response,
        ),
        ApplicationRequest::SessionFormGet {
            session_id,
            form_id,
        } => json_or(
            application
                .session_form_get(principal, session_id, form_id)
                .await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        ApplicationRequest::SessionFormState {
            session_id,
            form_id,
        } => json_or(
            application
                .session_form_state(principal, session_id, form_id)
                .await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        ApplicationRequest::SessionFormReply {
            session_id,
            form_id,
            request,
        } => empty_or(
            application
                .session_form_reply(principal, session_id, form_id, request)
                .await,
            StatusCode::NO_CONTENT,
            form_reply_error_response,
        ),
        ApplicationRequest::SessionFormCancel {
            session_id,
            form_id,
        } => empty_or(
            application
                .session_form_cancel(principal, session_id, form_id)
                .await,
            StatusCode::NO_CONTENT,
            form_cancel_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

pub(super) async fn execute_session_config(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionRename {
            session_id,
            request,
        } => empty_or(
            application
                .session_rename(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionAgentSelect {
            session_id,
            request,
        } => empty_or(
            application
                .session_agent_select(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionPresetGet(session) => json_or(
            application.session_preset_get(principal, session).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionPresetSelect {
            session_id,
            request,
        } => empty_or(
            application
                .session_preset_select(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionModelSelect {
            session_id,
            request,
        } => empty_or(
            application
                .session_model_select(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionSandboxWorktreeConfigGet(session) => json_or(
            application
                .session_sandbox_worktree_config_get(principal, session)
                .await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionSandboxWorktreeConfigCreate {
            session_id,
            request,
        } => json_or(
            application
                .session_sandbox_worktree_config_create(principal, session_id, request)
                .await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}

pub(super) async fn execute_instructions(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::SessionSubagentModelGet(session) => json_or(
            application
                .session_subagent_model_get(principal, session)
                .await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionSubagentModelSet {
            session_id,
            request,
        } => empty_or(
            application
                .session_subagent_model_set(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionSubagentModelClear(session) => empty_or(
            application
                .session_subagent_model_clear(principal, session)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionPendingList(session) => json_or(
            application.session_pending_list(principal, session).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::SessionCapabilityPut {
            session_id,
            request,
        } => empty_or(
            application
                .session_capability_put(principal, session_id, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::InstructionEntryList(session_id) => json_or(
            application
                .instruction_entry_list(principal, session_id)
                .await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::InstructionInspect(session_id) => json_or(
            application.instruction_inspect(principal, session_id).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        ApplicationRequest::InstructionEntryPut {
            session_id,
            key,
            request,
        } => empty_or(
            application
                .instruction_entry_put(principal, session_id, key, request)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        ApplicationRequest::InstructionEntryRemove { session_id, key } => empty_or(
            application
                .instruction_entry_remove(principal, session_id, key)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
        _ => unreachable!("variant routed by exhaustive execute_application"),
    }
}
