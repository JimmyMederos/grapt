//! Atomic startup selection uses the existing Session creation route.

use super::route;
use super::{bounded_body, json_response, ApiClient, ApiClientError, MAX_RESPONSE_BODY_BYTES};
use crate::StartupSelection;
use grapt_api::u3a::{DtoString, LocationRefDto, ModelRefDto};
use grapt_api::SessionCreateRequestDto;
use grapt_api::{SessionResponseDto, WireId};
use grapt_client_transport::contract::Operation;
use grapt_schema::tri_state_ledger::U3aSessionCreateLocation;
use grapt_schema::{Optional, OptionalNullable, Required};
use serde::Serialize;

impl ApiClient {
    pub async fn create_session(&self) -> Result<SessionResponseDto, ApiClientError> {
        self.create_session_with(
            OptionalNullable::absent(),
            &StartupSelection::default(),
            grapt_types::SessionLaunch::Headless,
        )
        .await
    }

    /// Creates a Session at an explicit directory; the server resolves its project.
    pub async fn create_session_at(
        &self,
        directory: DtoString,
    ) -> Result<SessionResponseDto, ApiClientError> {
        self.create_session_at_selected(
            directory,
            &StartupSelection::default(),
            grapt_types::SessionLaunch::Headless,
        )
        .await
    }

    /// The server validates both choices before creating the Session.
    /// `launch` is how the Session will be driven: a launcher that opens the
    /// terminal interface states `interactive`, a headless run `headless`.
    pub async fn create_session_at_selected(
        &self,
        directory: DtoString,
        selection: &StartupSelection,
        launch: grapt_types::SessionLaunch,
    ) -> Result<SessionResponseDto, ApiClientError> {
        let location = LocationRefDto::new(Required::new(directory), Optional::absent());
        self.create_session_with(OptionalNullable::value(location), selection, launch)
            .await
    }

    async fn create_session_with(
        &self,
        location: OptionalNullable<LocationRefDto, U3aSessionCreateLocation>,
        selection: &StartupSelection,
        launch: grapt_types::SessionLaunch,
    ) -> Result<SessionResponseDto, ApiClientError> {
        let agent = match &selection.agent {
            Some(agent) => OptionalNullable::value(
                WireId::parse(agent.as_str().to_owned()).ok_or(ApiClientError::Encode)?,
            ),
            None => OptionalNullable::absent(),
        };
        let model = match &selection.model {
            Some(model) => OptionalNullable::value(ModelRefDto::new(
                Required::new(
                    WireId::parse(model.model.as_str().to_owned()).ok_or(ApiClientError::Encode)?,
                ),
                Required::new(
                    WireId::parse(model.provider.as_str().to_owned())
                        .ok_or(ApiClientError::Encode)?,
                ),
                Optional::absent(),
            )),
            None => OptionalNullable::absent(),
        };
        let body = SessionCreateRequestDto::new(OptionalNullable::absent(), agent, model, location);
        // The server records the stated mode at admission. A headless run may
        // legitimately have no window, so a window that later attaches and
        // leaves must not end it; a Session created for the terminal interface
        // is interactive and ends with its window.
        self.post_create(launch, &body).await
    }
}

impl ApiClient {
    /// `POST api/session` carrying the launch mode the creating client states.
    ///
    /// Separate from the shared `send_wire` so those callers need not name a
    /// mode they have none of; here the header is the whole point of the call.
    async fn post_create<B>(
        &self,
        launch: grapt_types::SessionLaunch,
        body: &B,
    ) -> Result<SessionResponseDto, ApiClientError>
    where
        B: Serialize + ?Sized,
    {
        let bytes = serde_json::to_vec(body).map_err(|_| ApiClientError::Encode)?;
        if bytes.len() > self.limits.values().stdin_bytes {
            return Err(ApiClientError::ResponseTooLarge {
                maximum: self.limits.values().stdin_bytes,
            });
        }
        let request = self
            .exchange(&route::to(Operation::SessionCreate, None)?.with_body(bytes))
            .header("x-grapt-launch", launch.as_str());
        let response = request.send().await?;
        let response = json_response(response).await?;
        let body = bounded_body(response, MAX_RESPONSE_BODY_BYTES).await?;
        serde_json::from_slice(&body).map_err(|_| ApiClientError::Decode)
    }
}
