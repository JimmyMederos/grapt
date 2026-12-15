use super::{route, ApiClient, ApiClientError};
use crate::contract::{Operation, SessionOperation};
use grapt_api::wire::{InstructionEntryPutDto, SessionCapabilityPutDto};
use grapt_api::{SessionCreateRequestDto, SessionResponseDto};
use grapt_types::SessionId;

impl ApiClient {
    pub async fn create_seat(
        &self,
        body: &SessionCreateRequestDto,
    ) -> Result<SessionResponseDto, ApiClientError> {
        self.send_wire(&route::json(
            route::to(Operation::Session(SessionOperation::Create), None)?,
            body,
        )?)
        .await
    }

    pub async fn put_seat_entry(
        &self,
        session: &SessionId,
        key: &str,
        body: &InstructionEntryPutDto,
    ) -> Result<(), ApiClientError> {
        self.send_wire_empty(&route::json(
            route::named(
                Operation::Session(SessionOperation::InstructionEntryPut),
                Some(session),
                key,
            )?,
            body,
        )?)
        .await
    }

    pub async fn put_seat_capability(
        &self,
        session: &SessionId,
        body: &SessionCapabilityPutDto,
    ) -> Result<(), ApiClientError> {
        self.send_wire_empty(&route::json(
            route::to(
                Operation::Session(SessionOperation::CapabilityPut),
                Some(session),
            )?,
            body,
        )?)
        .await
    }
}
