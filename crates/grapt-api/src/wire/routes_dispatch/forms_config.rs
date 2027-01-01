//! Application dispatch for forms, session configuration, and instructions.

use axum::http::StatusCode;
use axum::response::Response;

use crate::wire::{ApplicationPort, FormRequest, InstructionRequest, SessionConfigRequest};
use crate::SealedPrincipal;

use super::errors::{
    form_cancel_error_response, form_create_error_response, form_lookup_error_response,
    form_reply_error_response, session_lookup_error_response,
};
use super::{empty_or, json_or};

pub(super) async fn execute_forms(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: FormRequest,
) -> Response {
    use FormRequest as R;
    match request {
        R::GlobalGet { form_id, query } => json_or(
            application.global_form_get(principal, form_id, query).await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        R::GlobalState { form_id, query } => json_or(
            application
                .global_form_state(principal, form_id, query)
                .await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        R::GlobalReply {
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
        R::GlobalCancel { form_id, query } => empty_or(
            application
                .global_form_cancel(principal, form_id, query)
                .await,
            StatusCode::NO_CONTENT,
            form_cancel_error_response,
        ),
        R::SessionList(session) => json_or(
            application.session_form_list(principal, session).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        R::SessionCreate {
            session_id,
            request,
        } => json_or(
            application
                .session_form_create(principal, session_id, request)
                .await,
            StatusCode::OK,
            form_create_error_response,
        ),
        R::SessionGet {
            session_id,
            form_id,
        } => json_or(
            application
                .session_form_get(principal, session_id, form_id)
                .await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        R::SessionState {
            session_id,
            form_id,
        } => json_or(
            application
                .session_form_state(principal, session_id, form_id)
                .await,
            StatusCode::OK,
            form_lookup_error_response,
        ),
        R::SessionReply {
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
        R::SessionCancel {
            session_id,
            form_id,
        } => empty_or(
            application
                .session_form_cancel(principal, session_id, form_id)
                .await,
            StatusCode::NO_CONTENT,
            form_cancel_error_response,
        ),
    }
}

pub(super) async fn execute_session_config(
    app: &dyn ApplicationPort,
    p: SealedPrincipal,
    request: SessionConfigRequest,
) -> Response {
    use SessionConfigRequest as R;
    let err = session_lookup_error_response;
    let ok = StatusCode::OK;
    let nc = StatusCode::NO_CONTENT;
    match request {
        R::Rename {
            session_id: s,
            request: r,
        } => empty_or(app.session_rename(p, s, r).await, nc, err),
        R::AgentSelect {
            session_id: s,
            request: r,
        } => empty_or(app.session_agent_select(p, s, r).await, nc, err),
        R::PresetGet(s) => json_or(app.session_preset_get(p, s).await, ok, err),
        R::PresetSelect {
            session_id: s,
            request: r,
        } => empty_or(app.session_preset_select(p, s, r).await, nc, err),
        R::ModelSelect {
            session_id: s,
            request: r,
        } => empty_or(app.session_model_select(p, s, r).await, nc, err),
        R::SandboxWorktreeConfigGet(s) => {
            json_or(app.session_sandbox_worktree_config_get(p, s).await, ok, err)
        }
        R::SandboxWorktreeConfigCreate {
            session_id: s,
            request: r,
        } => json_or(
            app.session_sandbox_worktree_config_create(p, s, r).await,
            ok,
            err,
        ),
        R::SubagentModelGet(s) => json_or(app.session_subagent_model_get(p, s).await, ok, err),
        R::SubagentModelSet {
            session_id: s,
            request: r,
        } => empty_or(app.session_subagent_model_set(p, s, r).await, nc, err),
        R::SubagentModelClear(s) => empty_or(app.session_subagent_model_clear(p, s).await, nc, err),
        R::CapabilityPut {
            session_id: s,
            request: r,
        } => empty_or(app.session_capability_put(p, s, r).await, nc, err),
    }
}

pub(super) async fn execute_instructions(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: InstructionRequest,
) -> Response {
    match request {
        InstructionRequest::EntryList(session_id) => json_or(
            application
                .instruction_entry_list(principal, session_id)
                .await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        InstructionRequest::Inspect(session_id) => json_or(
            application.instruction_inspect(principal, session_id).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        InstructionRequest::Context(session_id) => json_or(
            application.session_context(principal, session_id).await,
            StatusCode::OK,
            session_lookup_error_response,
        ),
        InstructionRequest::EntryPut {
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
        InstructionRequest::EntryRemove { session_id, key } => empty_or(
            application
                .instruction_entry_remove(principal, session_id, key)
                .await,
            StatusCode::NO_CONTENT,
            session_lookup_error_response,
        ),
    }
}
