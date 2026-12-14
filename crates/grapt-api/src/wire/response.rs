//! One bounded success encoder, a small nonrecursive typed refusal, and the
//! shared typed refusals every route answers with.
use crate::wire::{
    encode_page, ApplicationUnavailable, ApplicationUnavailableError, DtoCodecError, DtoString,
    InvalidRequestErrorDto, InvalidRequestErrorDtoTag, ServiceUnavailableErrorDto,
    ServiceUnavailableErrorDtoTag, UnauthorizedErrorDto, UnauthorizedErrorDtoTag, UnknownErrorDto,
    UnknownErrorDtoTag, WireLimits, WIRE_PRODUCTION_LIMITS,
};
use axum::http::{header::CONTENT_TYPE, StatusCode};
use axum::response::{IntoResponse, Response};
use grapt_schema::{OptionalNullable, Required};
use serde::Serialize;

pub(super) fn json<T: Serialize>(status: StatusCode, value: &T) -> Response {
    let limits = match WireLimits::production() {
        Ok(limits) => limits,
        Err(_) => return refusal(DtoCodecError::Limits),
    };
    match encode_page(value, limits) {
        Ok(body) => (status, [(CONTENT_TYPE, "application/json")], body).into_response(),
        Err(error) => refusal(error),
    }
}

fn refusal(error: DtoCodecError) -> Response {
    let text = match error {
        DtoCodecError::PageBytes => format!(
            "Response exceeds the {}-byte encoded page bound",
            WIRE_PRODUCTION_LIMITS.page_bytes
        ),
        DtoCodecError::Limits => "Response DTO limits are unavailable".into(),
        _ => "Response DTO encoding failed".into(),
    };
    let Ok(message) = DtoString::try_new(text) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(CONTENT_TYPE, "application/json")],
            r#"{"_tag":"UnknownError","message":"Response DTO encoding failed"}"#,
        )
            .into_response();
    };
    // The refusal is a few bounded literals, independent of the failed DTO.
    // It must not re-enter the success encoder that just refused the response.
    let error = UnknownErrorDto::new(
        Required::new(UnknownErrorDtoTag::UnknownError),
        Required::new(message),
        OptionalNullable::absent(),
    );
    let body = match serde_json::to_vec(&error) {
        Ok(body) => body,
        Err(_) => br#"{"_tag":"UnknownError","message":"Response DTO encoding failed"}"#.to_vec(),
    };
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

pub(super) fn bounded_literal(value: &'static str) -> Option<DtoString> {
    DtoString::try_new(value).ok()
}

pub(super) fn invalid_request_response(message: &'static str) -> Response {
    let Some(message) = bounded_literal(message) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let body = InvalidRequestErrorDto::new(
        Required::new(InvalidRequestErrorDtoTag::InvalidRequestError),
        Required::new(message),
        OptionalNullable::absent(),
        OptionalNullable::absent(),
    );
    json(StatusCode::BAD_REQUEST, &body)
}

pub(crate) fn unauthorized_response() -> Response {
    let Some(message) = bounded_literal("authentication required") else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let body = UnauthorizedErrorDto::new(
        Required::new(UnauthorizedErrorDtoTag::UnauthorizedError),
        Required::new(message),
    );
    json(StatusCode::UNAUTHORIZED, &body)
}

/// The answer to an in-process request after its host closed local ingress.
pub(crate) fn host_stopped_response() -> Response {
    let (Some(message), Some(service)) = (
        bounded_literal("host stopped"),
        bounded_literal("embedded host"),
    ) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let body = ServiceUnavailableErrorDto::new(
        Required::new(ServiceUnavailableErrorDtoTag::ServiceUnavailableError),
        Required::new(message),
        OptionalNullable::value(service),
    );
    json(StatusCode::SERVICE_UNAVAILABLE, &body)
}

pub(super) fn unavailable_response(
    unavailable: Result<ApplicationUnavailable, ApplicationUnavailableError>,
) -> Response {
    let Ok(unavailable) = unavailable else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(message) = bounded_literal("service unavailable") else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(service) = bounded_literal(unavailable.service()) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let body = ServiceUnavailableErrorDto::new(
        Required::new(ServiceUnavailableErrorDtoTag::ServiceUnavailableError),
        Required::new(message),
        OptionalNullable::value(service),
    );
    json(StatusCode::SERVICE_UNAVAILABLE, &body)
}
