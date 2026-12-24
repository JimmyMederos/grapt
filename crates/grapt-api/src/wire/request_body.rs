//! Bounded request body decoding for authenticated routes.

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use grapt_schema::{OptionalNullable, Required};
use serde::de::DeserializeOwned;

use super::response::{bounded_literal, json, unavailable_response};
use super::ApplicationUnavailable;
use crate::wire::limits::{MAX_METADATA_BYTES, MAX_REQUEST_DTO_BYTES};
use crate::wire::{
    decode_image_prompt, decode_page, decode_request, InvalidRequestError1Dto,
    InvalidRequestError1DtoTag, McpReplaceRequestDto, PromptRequestDto, SessionForkRequestDto,
    WireLimits, MAX_CATALOG_ROWS,
};

fn invalid_body_response(message: &'static str) -> Response {
    let Some(message) = bounded_literal(message) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let body = InvalidRequestError1Dto::new(
        Required::new(InvalidRequestError1DtoTag::InvalidRequestError),
        Required::new(message),
        OptionalNullable::absent(),
        OptionalNullable::absent(),
    );
    json(StatusCode::BAD_REQUEST, &body)
}

pub(super) async fn image_prompt_body(
    request: Request<Body>,
) -> Result<PromptRequestDto, Response> {
    let bytes = to_bytes(request.into_body(), 4 * 1024 * 1024)
        .await
        .map_err(|_| invalid_body_response("image prompt body exceeds its bound"))?;
    if bytes.is_empty() {
        return Err(invalid_body_response("request body is required"));
    }
    decode_image_prompt(&bytes).map_err(|_| invalid_body_response("invalid image prompt body"))
}

/// A Session's whole MCP server set: as many servers as one request may name,
/// each within the metadata bound a server added alone has.
pub(super) async fn mcp_replace_body(
    request: Request<Body>,
) -> Result<McpReplaceRequestDto, Response> {
    let bytes = to_bytes(request.into_body(), MAX_CATALOG_ROWS * MAX_METADATA_BYTES)
        .await
        .map_err(|_| invalid_body_response("request body exceeds its bound"))?;
    if bytes.is_empty() {
        return Err(invalid_body_response("request body is required"));
    }
    let limits = WireLimits::production()
        .map_err(|_| unavailable_response(ApplicationUnavailable::try_new("dto-limits")))?;
    decode_page(&bytes, limits).map_err(|_| invalid_body_response("invalid request body"))
}

pub(super) async fn fork_body(request: Request<Body>) -> Result<SessionForkRequestDto, Response> {
    let bytes = to_bytes(request.into_body(), MAX_REQUEST_DTO_BYTES)
        .await
        .map_err(|_| invalid_body_response("request body exceeds its bound"))?;
    let limits = WireLimits::production()
        .map_err(|_| unavailable_response(ApplicationUnavailable::try_new("dto-limits")))?;
    let bytes = if bytes.is_empty() {
        b"{}".as_slice()
    } else {
        &bytes
    };
    decode_request(bytes, limits).map_err(|_| invalid_body_response("invalid fork request body"))
}

pub(in crate::wire) async fn body<T>(request: Request<Body>) -> Result<T, Response>
where
    T: DeserializeOwned,
{
    let bytes = to_bytes(request.into_body(), MAX_REQUEST_DTO_BYTES)
        .await
        .map_err(|_| invalid_body_response("request body exceeds its bound"))?;
    if bytes.is_empty() {
        return Err(invalid_body_response("request body is required"));
    }
    let limits = WireLimits::production()
        .map_err(|_| unavailable_response(ApplicationUnavailable::try_new("dto-limits")))?;
    decode_request(&bytes, limits).map_err(|_| invalid_body_response("invalid request body"))
}
