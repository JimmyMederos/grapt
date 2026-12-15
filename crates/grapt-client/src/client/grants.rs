//! The inventory is a projection of the authenticated service, never authority.
use super::prepared::{Accepted, Done, PreparedCall, Revoke, Route, SelectionStamp, Step};
use super::*;
use grapt_api::wire::{
    SandboxGrantDto, SandboxGrantListResponseDto, SandboxGrantRevokeResponseDto,
    SandboxGrantRevokeStateDto,
};
use std::sync::Arc;

/// Why the service's sandbox grants could not be read or revoked.
#[derive(Debug, Error)]
pub enum GrantError {
    #[error("Choose a session before inspecting permissions")]
    NoSessionToInspect,
    #[error("Choose a session before revoking a grant")]
    NoSessionToRevoke,
    #[error("{0}")]
    Client(#[from] ClientError),
    #[error("{0}")]
    ListBody(#[source] serde_json::Error),
    #[error("{0}")]
    EncodeRevocation(#[source] serde_json::Error),
}

/// The grant revocation route refused the request or response JSON.
#[derive(Debug, Error)]
#[error("sandbox grant revoke returned a body this client cannot read: {0}")]
pub struct GrantRevocationBodyError(#[source] serde_json::Error);

// Keep ClientError comparable by the diagnostic it formerly stored for this
// route. The original codec error remains available to Error::source.
impl PartialEq for GrantRevocationBodyError {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_string() == other.0.to_string()
    }
}

impl Eq for GrantRevocationBodyError {}

#[derive(Debug)]
pub(super) struct State {
    session: Option<SessionWireId>,
    rows: Result<Vec<SandboxGrantDto>, Arc<GrantError>>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            session: None,
            rows: Ok(Vec::new()),
        }
    }
}

impl State {
    pub(super) fn for_session(
        &self,
        selected: Option<&SessionWireId>,
    ) -> Result<Option<&[SandboxGrantDto]>, Arc<GrantError>> {
        if self.session.as_ref() != selected || self.session.is_none() {
            return Ok(None);
        }
        self.rows
            .as_ref()
            .map(|rows| Some(rows.as_slice()))
            .map_err(Arc::clone)
    }

    pub(super) fn set(
        &mut self,
        session: SessionWireId,
        rows: Result<Vec<SandboxGrantDto>, Arc<GrantError>>,
    ) -> Result<(), Arc<GrantError>> {
        self.session = Some(session);
        self.rows = rows;
        self.rows.as_ref().map(|_| ()).map_err(Clone::clone)
    }
}

impl<C: Connection> Client<C> {
    pub fn sandbox_grants(&self) -> Result<Option<&[SandboxGrantDto]>, Arc<GrantError>> {
        self.authority.grants_for(self.selected.as_ref())
    }

    pub fn refresh_sandbox_grants(&mut self) -> Result<(), Arc<GrantError>> {
        let session = self
            .selected
            .clone()
            .ok_or(GrantError::NoSessionToInspect)?;
        let result = self.ingest(
            Operation::Permission(PermissionOperation::SandboxGrantList),
            Some(&session),
            None,
            None,
            None,
            None,
        );
        self.install_grants(session, result)
    }

    /// Re-read the selected Session's grants off the loop.
    pub fn prepare_grants_refresh(&mut self) -> Result<PreparedCall, ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        let route = Route::new(
            Operation::Permission(PermissionOperation::SandboxGrantList),
            Some(&session),
        );
        let stamp = self.selection_stamp;
        self.prepare_call(Step::Grants(session.clone(), stamp), route)
    }

    /// The outcome, readable or not, is the inventory's: it is recorded and
    /// read back through [`Client::sandbox_grants`]. An answer from before
    /// another selection, even of the same Session again, is not recorded.
    pub(super) fn accept_grants(
        &mut self,
        (session, stamp): (SessionWireId, SelectionStamp),
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        self.still_selected(
            stamp,
            "The selection changed before the grant list arrived; it was not applied.",
        )?;
        let _ = self.install_grants(session, answer);
        Ok(Accepted::Done(Done::Applied))
    }

    fn install_grants(
        &mut self,
        session: SessionWireId,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<(), Arc<GrantError>> {
        let result = answer
            .map_err(GrantError::Client)
            .and_then(|bytes| {
                serde_json::from_slice::<SandboxGrantListResponseDto>(&bytes)
                    .map_err(GrantError::ListBody)
            })
            .map(|response| response.data().get().as_slice().to_vec());
        self.authority.set_grants(session, result.map_err(Arc::new))
    }

    pub fn revoke_sandbox_grant(&mut self, grant: &SandboxGrantDto) -> Result<String, GrantError> {
        let session = self.selected.clone().ok_or(GrantError::NoSessionToRevoke)?;
        let body = serde_json::to_vec(grant).map_err(GrantError::EncodeRevocation)?;
        let mut message = String::new();
        // Each server request is bounded; large legacy rules may require more
        // than one event. Never report completion from a pending response.
        for _ in 0..REVOKE_ROUNDS {
            let bytes = self.ingest(
                Operation::Permission(PermissionOperation::SandboxGrantRevoke),
                Some(&session),
                None,
                Some(body.clone()),
                None,
                None,
            )?;
            let complete;
            (message, complete) = revoked(&bytes)?;
            if complete {
                break;
            }
        }
        match self.refresh_sandbox_grants() {
            Ok(()) => Ok(message),
            Err(error) => Ok(format!("{message} Grant list refresh failed: {error}")),
        }
    }

    /// Revoke off the loop: each round is one step, until the service says
    /// the revocation is complete or the rounds run out.
    pub fn prepare_grant_revoke(
        &mut self,
        grant: &SandboxGrantDto,
    ) -> Result<PreparedCall, ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        let body = serde_json::to_vec(grant).map_err(GrantRevocationBodyError)?;
        self.revoke_round(Revoke {
            session,
            body,
            round: 1,
        })
    }

    pub(super) fn accept_revoke(
        &mut self,
        revoke: Revoke,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let (message, complete) = revoked(&answer?)?;
        if complete || revoke.round >= REVOKE_ROUNDS {
            return Ok(Accepted::Done(Done::Revoked(message)));
        }
        self.revoke_round(Revoke {
            round: revoke.round + 1,
            ..revoke
        })
        .map(Accepted::Next)
    }

    fn revoke_round(&mut self, revoke: Revoke) -> Result<PreparedCall, ClientError> {
        let session = revoke.session.clone();
        let route = Route {
            body: Some(revoke.body.clone()),
            ..Route::new(
                Operation::Permission(PermissionOperation::SandboxGrantRevoke),
                Some(&session),
            )
        };
        self.prepare_call(Step::Revoke(revoke), route)
    }
}

/// The most revocation requests one withdrawal sends.
const REVOKE_ROUNDS: u8 = 4;

/// The service's message on a revocation, and whether it is complete.
fn revoked(bytes: &[u8]) -> Result<(String, bool), ClientError> {
    let response: SandboxGrantRevokeResponseDto =
        serde_json::from_slice(bytes).map_err(GrantRevocationBodyError)?;
    let complete = *response.state().get() == SandboxGrantRevokeStateDto::Complete;
    Ok((response.message().get().as_str().to_owned(), complete))
}
