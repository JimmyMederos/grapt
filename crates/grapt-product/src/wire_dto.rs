//! JSON conversion and fixed response values for the application boundary.
use grapt_api::wire::{
    ApplicationFuture, ConflictErrorDto, InvalidRequestErrorDto, SessionActiveApplicationError,
    SessionNotFoundErrorDto, UnknownErrorDto,
};
use grapt_types::SessionId;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use super::read_refusal::ReadRefusal;

pub(crate) fn ready<T, E>(result: Result<T, E>) -> ApplicationFuture<T, E>
where
    T: Send + 'static,
    E: Send + 'static,
{
    Box::pin(async move { result })
}

pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|error| error.to_string())
}

pub(crate) fn invalid(message: impl ToString) -> InvalidRequestErrorDto {
    static_dto(json!({
        "_tag": "InvalidRequestError",
        "message": bounded_message(message),
    }))
}

pub(crate) fn not_found(session: &SessionId) -> SessionNotFoundErrorDto {
    static_dto(json!({
        "_tag": "SessionNotFoundError",
        "sessionID": session.as_str(),
        "message": "Session was not found",
    }))
}

pub(crate) fn conflict(message: impl ToString) -> ConflictErrorDto {
    static_dto(json!({
        "_tag": "ConflictError",
        "message": bounded_message(message),
        "resource": "execution",
    }))
}

pub(crate) fn unknown(message: impl ToString) -> UnknownErrorDto {
    static_dto(json!({
        "_tag": "UnknownError",
        "message": bounded_message(message),
    }))
}

pub(crate) fn bounded_message(message: impl ToString) -> String {
    let message = message.to_string();
    let mut end = message.len().min(1_024);
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_owned()
}

pub(crate) fn static_dto<T: DeserializeOwned>(value: Value) -> T {
    match serde_json::from_value(value) {
        Ok(value) => value,
        Err(error) => unreachable!("fixed Dogfood DTO failed to decode: {error}"),
    }
}

/// Why an active-session read failed: a busy reader or a genuine bad request.
///
/// The snapshot reader returns this detail for a capacity wait. The route
/// classifies it as busy and answers 503 with `Retry-After`.
pub(crate) fn active_read_failure(detail: &str) -> SessionActiveApplicationError {
    if detail == ReadRefusal::Busy.detail() {
        SessionActiveApplicationError::Busy
    } else {
        SessionActiveApplicationError::InvalidRequest(invalid(detail))
    }
}

pub(crate) fn followup_receipt_json(receipt: &grapt_session::subagent::FollowupReceipt) -> Value {
    use grapt_session::subagent::FollowupState;
    let (status, operation, reason) = match &receipt.state {
        FollowupState::Queued => ("queued", None, None),
        FollowupState::Started(operation) => ("started", Some(operation.as_str()), None),
        FollowupState::Consumed => ("delivered", None, None),
        FollowupState::Cancelled(reason) => ("cancelled", None, Some(reason.as_str())),
    };
    json!({"message_id":receipt.message.as_str(),"status":status,
        "operation_id":operation,"reason":reason})
}
