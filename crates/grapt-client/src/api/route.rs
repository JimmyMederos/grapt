//! Requests addressed through the shared frozen route table.
//!
//! A command names a contract [`Operation`] and its typed identities; the
//! path and method come from the table every client reads, never from a
//! hand-typed string here. The request stays bytes, so whichever transport
//! carries it, a socket or an in-process host, sends the same request.
use crate::contract::{FormOperation, Operation, PermissionOperation, SessionOperation};
use crate::transport::WireRequest;
use crate::wire::{self, FormWireId, PermissionWireId, SessionWireId, Spelled, WireError};
use grapt_api::wire::{CredentialIdDto, IntegrationAttemptIdDto, IntegrationIdDto};
use grapt_types::SessionId;
use serde::Serialize;

use super::{ApiClient, ApiClientError};

/// Address `operation`, optionally scoped to `session`.
pub fn to(
    operation: Operation,
    session: Option<&SessionId>,
) -> Result<WireRequest, ApiClientError> {
    let session = session.map(wire_session).transpose()?;
    WireRequest::new(operation, session.as_ref(), None).map_err(|_| ApiClientError::Encode)
}

/// Address `operation` for the server or entry `name` it names, optionally
/// scoped to `session`. A name the contract cannot place in one path segment
/// is refused before anything is sent.
pub fn named(
    operation: Operation,
    session: Option<&SessionId>,
    name: &str,
) -> Result<WireRequest, ApiClientError> {
    let session = session.map(wire_session).transpose()?;
    WireRequest::new(operation, session.as_ref(), Some(name))
        .map_err(|_| ApiClientError::InvalidEndpoint)
}

/// Address `operation` on one connection's integration, and on its sign-in
/// `attempt` where the route names one.
pub fn integration(
    operation: Operation,
    integration: &IntegrationIdDto,
    attempt: Option<&IntegrationAttemptIdDto>,
) -> Result<WireRequest, ApiClientError> {
    WireRequest::integration(operation, integration, attempt).map_err(|_| ApiClientError::Encode)
}

/// Address `operation` on one stored credential.
pub fn credential(
    operation: Operation,
    credential: &CredentialIdDto,
) -> Result<WireRequest, ApiClientError> {
    WireRequest::credential(operation, credential).map_err(|_| ApiClientError::Encode)
}

/// Address one durable message of `session`, by the id the service gave it.
pub fn message(session: &SessionId, message: &str) -> Result<WireRequest, ApiClientError> {
    let message = wire::message_id(message).map_err(refused)?;
    typed(
        Operation::Session(SessionOperation::MessageGet),
        session,
        &message,
    )
}

/// Address `session`'s durable history.
pub fn history(session: &SessionId) -> Result<WireRequest, ApiClientError> {
    WireRequest::durable_messages(&wire_session(session)?).map_err(|_| ApiClientError::Encode)
}

/// Scope `request` to the project location at `directory`, when there is one.
pub fn located(request: WireRequest, directory: Option<&str>) -> WireRequest {
    match directory {
        Some(directory) => request.with_query("location[directory]", directory),
        None => request,
    }
}

/// Parse a permission request id received from the service.
pub fn permission(value: &str) -> Result<PermissionWireId, ApiClientError> {
    wire::permission_id(value).map_err(refused)
}

/// Parse a form id received from the service.
pub fn form(value: &str) -> Result<FormWireId, ApiClientError> {
    wire::form_id(value).map_err(refused)
}

/// Address the reply to one permission request of `session`.
pub fn permission_reply(
    session: &SessionId,
    permission: &PermissionWireId,
) -> Result<WireRequest, ApiClientError> {
    typed(
        Operation::Permission(PermissionOperation::SessionReply),
        session,
        permission,
    )
}

/// Address the cancellation of one form of `session`.
pub fn form_cancel(session: &SessionId, form: &FormWireId) -> Result<WireRequest, ApiClientError> {
    typed(Operation::Form(FormOperation::SessionCancel), session, form)
}

fn typed<S: Spelled>(
    operation: Operation,
    session: &SessionId,
    resource: &S,
) -> Result<WireRequest, ApiClientError> {
    WireRequest::new_typed(operation, Some(&wire_session(session)?), Some(resource))
        .map_err(|_| ApiClientError::Encode)
}

fn wire_session(session: &SessionId) -> Result<SessionWireId, ApiClientError> {
    ApiClient::wire_session(session.clone())
}

fn refused(error: WireError) -> ApiClientError {
    match error {
        WireError::Invalid { what, value } => ApiClientError::InvalidIdentity { what, value },
        WireError::Codec { .. } | WireError::DtoCodec(_) => ApiClientError::Encode,
    }
}

/// Attach `body` as the request's JSON bytes.
pub fn json(
    request: WireRequest,
    body: &(impl Serialize + ?Sized),
) -> Result<WireRequest, ApiClientError> {
    let bytes = serde_json::to_vec(body).map_err(|_| ApiClientError::Encode)?;
    Ok(request.with_body(bytes))
}

#[cfg(test)]
mod tests;
