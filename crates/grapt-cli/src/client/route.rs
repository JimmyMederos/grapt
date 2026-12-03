//! Requests addressed through the shared frozen route table.
//!
//! A command names a contract [`Operation`] and its typed identities; the
//! path and method come from the table every client reads, never from a
//! hand-typed string here. The request stays bytes, so whichever transport
//! carries it, the remote HTTP client below or an in-process one, sends the
//! same request.
use grapt_client_transport::contract::{Method, Operation};
use grapt_client_transport::transport::WireRequest;
use grapt_client_transport::wire::{
    self, FormWireId, PermissionWireId, SessionWireId, Spelled, WireError,
};
use grapt_types::SessionId;
use serde::Serialize;

use super::{ApiClient, ApiClientError, ClientEndpoint};

/// Address `operation`, optionally scoped to `session`.
pub(crate) fn to(
    operation: Operation,
    session: Option<&SessionId>,
) -> Result<WireRequest, ApiClientError> {
    let session = session.map(wire_session).transpose()?;
    WireRequest::new(operation, session.as_ref(), None).map_err(|_| ApiClientError::Encode)
}

/// Parse a permission request id received from the service.
pub(crate) fn permission(value: &str) -> Result<PermissionWireId, ApiClientError> {
    wire::permission_id(value).map_err(refused)
}

/// Parse a form id received from the service.
pub(crate) fn form(value: &str) -> Result<FormWireId, ApiClientError> {
    wire::form_id(value).map_err(refused)
}

/// Address the reply to one permission request of `session`.
pub(crate) fn permission_reply(
    session: &SessionId,
    permission: &PermissionWireId,
) -> Result<WireRequest, ApiClientError> {
    typed(Operation::SessionPermissionReply, session, permission)
}

/// Address the cancellation of one form of `session`.
pub(crate) fn form_cancel(
    session: &SessionId,
    form: &FormWireId,
) -> Result<WireRequest, ApiClientError> {
    typed(Operation::SessionFormCancel, session, form)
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
        WireError::Codec { .. } => ApiClientError::Encode,
    }
}

/// Attach `body` as the request's JSON bytes.
pub(crate) fn json(
    request: WireRequest,
    body: &(impl Serialize + ?Sized),
) -> Result<WireRequest, ApiClientError> {
    let bytes = serde_json::to_vec(body).map_err(|_| ApiClientError::Encode)?;
    Ok(request.with_body(bytes))
}

impl ClientEndpoint {
    /// The method and URL `request` resolves to under this endpoint's root.
    /// Contract paths are absolute; they are joined below the root so an
    /// endpoint mounted under a path prefix keeps it.
    pub(super) fn address(
        &self,
        request: &WireRequest,
    ) -> Result<(reqwest::Method, reqwest::Url), ApiClientError> {
        let mut url = self.route(request.path().trim_start_matches('/'))?;
        if !request.query().is_empty() {
            url.query_pairs_mut().extend_pairs(
                request
                    .query()
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            );
        }
        let method = match request.operation().method() {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Patch => reqwest::Method::PATCH,
            Method::Delete => reqwest::Method::DELETE,
        };
        Ok((method, url))
    }
}

#[cfg(test)]
mod tests;
