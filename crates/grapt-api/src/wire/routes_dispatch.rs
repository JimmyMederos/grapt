//! Typed application dispatch and error mapping for the authenticated route set.

#[path = "routes_dispatch/catalog_mcp.rs"]
mod catalog_mcp;
#[path = "routes_dispatch/errors.rs"]
mod errors;
#[path = "routes_dispatch/forms_config.rs"]
mod forms_config;
#[path = "routes_dispatch/session.rs"]
mod session;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::wire::response::json;
use crate::wire::{ApplicationPort, ApplicationRequest};
use crate::SealedPrincipal;

use catalog_mcp::{execute_catalog, execute_mcp, execute_workspace};
#[cfg(test)]
pub(super) use errors::{
    catalog_error_response, form_cancel_error_response, form_create_error_response,
    form_lookup_error_response, form_reply_error_response, permission_error_response,
    project_list_error_response, session_active_error_response, session_list_error_response,
    session_lookup_error_response, session_messages_error_response, session_prompt_error_response,
    session_shell_error_response,
};
use forms_config::{execute_forms, execute_instructions, execute_session_config};
use session::{
    execute_permissions, execute_session_edit, execute_session_lifecycle, execute_session_turns,
};

pub(super) async fn execute_application(
    application: &dyn ApplicationPort,
    principal: SealedPrincipal,
    request: ApplicationRequest,
) -> Response {
    match request {
        ApplicationRequest::HostControl(r) => json_or(
            application.host_control(principal, r).await,
            StatusCode::OK,
            errors::session_prompt_error_response,
        ),
        ApplicationRequest::Catalog(r) => execute_catalog(application, principal, r).await,
        ApplicationRequest::Workspace(r) => execute_workspace(application, principal, r).await,
        ApplicationRequest::Mcp(r) => execute_mcp(application, principal, r).await,
        ApplicationRequest::Form(r) => execute_forms(application, principal, r).await,
        ApplicationRequest::Permission(r) => execute_permissions(application, principal, r).await,
        ApplicationRequest::Instruction(r) => execute_instructions(application, principal, r).await,
        ApplicationRequest::Session(r) => {
            execute_session_lifecycle(application, principal, r).await
        }
        ApplicationRequest::SessionConfig(r) => {
            execute_session_config(application, principal, r).await
        }
        ApplicationRequest::SessionTurn(r) => {
            execute_session_turns(application, principal, r).await
        }
        ApplicationRequest::SessionEdit(r) => execute_session_edit(application, principal, r).await,
    }
}

fn json_or<T: serde::Serialize, E>(
    result: Result<T, E>,
    status: StatusCode,
    on_err: impl FnOnce(E) -> Response,
) -> Response {
    match result {
        Ok(value) => json(status, &value),
        Err(error) => on_err(error),
    }
}

fn empty_or<T, E>(
    result: Result<T, E>,
    status: StatusCode,
    on_err: impl FnOnce(E) -> Response,
) -> Response {
    match result {
        Ok(_) => status.into_response(),
        Err(error) => on_err(error),
    }
}

fn bad_request<E: serde::Serialize>(error: E) -> Response {
    json(StatusCode::BAD_REQUEST, &error)
}
