use super::{route, ApiClient, ApiClientError};
use grapt_api::u3a::{InstructionEntryPutDto, SessionCapabilityPutDto};
use grapt_api::{SessionCreateRequestDto, SessionResponseDto};
use grapt_client_transport::contract::Operation;
use grapt_types::SessionId;

impl ApiClient {
    pub(crate) async fn create_seat(
        &self,
        body: &SessionCreateRequestDto,
    ) -> Result<SessionResponseDto, ApiClientError> {
        self.send_wire(&route::json(
            route::to(Operation::SessionCreate, None)?,
            body,
        )?)
        .await
    }

    pub(crate) async fn put_seat_entry(
        &self,
        session: &SessionId,
        key: &str,
        body: &InstructionEntryPutDto,
    ) -> Result<(), ApiClientError> {
        self.send_wire_empty(&route::json(
            route::named(Operation::InstructionEntryPut, Some(session), key)?,
            body,
        )?)
        .await
    }

    pub(crate) async fn put_seat_capability(
        &self,
        session: &SessionId,
        body: &SessionCapabilityPutDto,
    ) -> Result<(), ApiClientError> {
        self.send_wire_empty(&route::json(
            route::to(Operation::SessionCapabilityPut, Some(session))?,
            body,
        )?)
        .await
    }
}
