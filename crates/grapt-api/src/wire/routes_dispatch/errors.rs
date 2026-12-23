//! HTTP error response mapping for typed application port errors.

use axum::http::StatusCode;
use axum::response::Response;

use crate::wire::response::{json, unavailable_response};
use crate::wire::{
    ApplicationUnavailable, CatalogApplicationError, FormCancelApplicationError,
    FormCreateApplicationError, FormLookupApplicationError, FormReplyApplicationError,
    PermissionApplicationError, SessionActiveApplicationError, SessionCompactApplicationError,
    SessionCreateApplicationError, SessionListApplicationError, SessionLookupApplicationError,
    SessionMessageApplicationError, SessionMessagesApplicationError, SessionPromptApplicationError,
    SessionReconcileApplicationError, SessionRewindApplicationError, SessionShellApplicationError,
    SessionUndoApplicationError,
};

pub(super) fn session_message_error_response(error: SessionMessageApplicationError) -> Response {
    match error {
        SessionMessageApplicationError::Unavailable => history_read_unavailable(),
        SessionMessageApplicationError::InvalidRequest(error) => {
            json(StatusCode::BAD_REQUEST, &error)
        }
        SessionMessageApplicationError::SessionNotFound(error) => {
            json(StatusCode::NOT_FOUND, &error)
        }
        SessionMessageApplicationError::MessageNotFound(error) => {
            json(StatusCode::NOT_FOUND, &error)
        }
        SessionMessageApplicationError::Unknown(error) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &error)
        }
    }
}

pub(in crate::wire::routes) fn catalog_error_response(error: CatalogApplicationError) -> Response {
    match error {
        CatalogApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        CatalogApplicationError::Unavailable(value) => unavailable_response(Ok(value)),
    }
}

/// A listing refused for want of a free reader is retried shortly.
pub(in crate::wire::routes) fn project_list_error_response(
    error: CatalogApplicationError,
) -> Response {
    let retry = matches!(error, CatalogApplicationError::Unavailable(_));
    let mut response = catalog_error_response(error);
    if retry {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("1"),
        );
    }
    response
}

fn history_read_unavailable() -> Response {
    retryable_unavailable("history-read")
}

fn retryable_unavailable(service: &'static str) -> Response {
    let mut response = unavailable_response(ApplicationUnavailable::try_new(service));
    response.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("1"),
    );
    response
}

/// A reader that was busy is a transient wait, never a bad request.
///
/// This is the active-session twin of [`history_read_unavailable`]: the same 503
/// and the same `Retry-After`, because a caller that retries on one must retry on
/// the other. Only a genuinely unacceptable request stays a 400.
pub(in crate::wire::routes) fn session_active_error_response(
    error: SessionActiveApplicationError,
) -> Response {
    match error {
        SessionActiveApplicationError::Busy => history_read_unavailable(),
        SessionActiveApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
    }
}

/// A create the writer could not take is retried shortly, like a busy read.
pub(in crate::wire::routes) fn session_create_error_response(
    error: SessionCreateApplicationError,
) -> Response {
    match error {
        SessionCreateApplicationError::Unavailable => retryable_unavailable("session-create"),
        SessionCreateApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
    }
}

pub(in crate::wire::routes) fn session_list_error_response(
    error: SessionListApplicationError,
) -> Response {
    match error {
        SessionListApplicationError::Unavailable => history_read_unavailable(),
        SessionListApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        SessionListApplicationError::InvalidCursor(value) => json(StatusCode::BAD_REQUEST, &value),
    }
}

pub(in crate::wire::routes) fn session_lookup_error_response(
    error: SessionLookupApplicationError,
) -> Response {
    match error {
        SessionLookupApplicationError::Unavailable => history_read_unavailable(),
        SessionLookupApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionLookupApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
    }
}

pub(in crate::wire::routes) fn session_messages_error_response(
    error: SessionMessagesApplicationError,
) -> Response {
    match error {
        SessionMessagesApplicationError::Unavailable => history_read_unavailable(),
        SessionMessagesApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionMessagesApplicationError::InvalidCursor(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionMessagesApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        SessionMessagesApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(in crate::wire::routes) fn session_prompt_error_response(
    error: SessionPromptApplicationError,
) -> Response {
    match error {
        SessionPromptApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionPromptApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        SessionPromptApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
    }
}

pub(in crate::wire::routes) fn session_compact_error_response(
    error: SessionCompactApplicationError,
) -> Response {
    match error {
        SessionCompactApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionCompactApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        SessionCompactApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
    }
}

pub(in crate::wire::routes) fn form_create_error_response(
    error: FormCreateApplicationError,
) -> Response {
    match error {
        FormCreateApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        FormCreateApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormCreateApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
        FormCreateApplicationError::Unavailable => retryable_unavailable("form"),
        FormCreateApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(in crate::wire::routes) fn form_lookup_error_response(
    error: FormLookupApplicationError,
) -> Response {
    match error {
        FormLookupApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        FormLookupApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormLookupApplicationError::FormNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormLookupApplicationError::Unavailable => retryable_unavailable("form"),
    }
}

// The frozen form statuses distinguish a missing form (404), a form that has
// already settled (409), and an answer the client can correct (400).
pub(in crate::wire::routes) fn form_reply_error_response(
    error: FormReplyApplicationError,
) -> Response {
    match error {
        FormReplyApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        FormReplyApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormReplyApplicationError::FormNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormReplyApplicationError::FormAlreadySettled(value) => json(StatusCode::CONFLICT, &value),
        FormReplyApplicationError::FormInvalidAnswer(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        FormReplyApplicationError::Unavailable => retryable_unavailable("form"),
        FormReplyApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(in crate::wire::routes) fn form_cancel_error_response(
    error: FormCancelApplicationError,
) -> Response {
    match error {
        FormCancelApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        FormCancelApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormCancelApplicationError::FormNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        FormCancelApplicationError::FormAlreadySettled(value) => json(StatusCode::CONFLICT, &value),
        FormCancelApplicationError::Unavailable => retryable_unavailable("form"),
        FormCancelApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(in crate::wire::routes) fn permission_error_response(
    error: PermissionApplicationError,
) -> Response {
    match error {
        PermissionApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        PermissionApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        PermissionApplicationError::PermissionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        PermissionApplicationError::PermissionNotLive(value) => json(StatusCode::CONFLICT, &value),
        PermissionApplicationError::Busy => history_read_unavailable(),
        PermissionApplicationError::Unavailable(value) => unavailable_response(Ok(value)),
        PermissionApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(super) fn session_rewind_error_response(error: SessionRewindApplicationError) -> Response {
    match error {
        SessionRewindApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionRewindApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        SessionRewindApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
        SessionRewindApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(super) fn session_undo_error_response(error: SessionUndoApplicationError) -> Response {
    match error {
        SessionUndoApplicationError::InvalidRequest(value) => json(StatusCode::BAD_REQUEST, &value),
        SessionUndoApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        SessionUndoApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
        SessionUndoApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

/// The frozen operation declares 400 and 404. A Session busy with a turn
/// answers 409 and an unrecorded run 500, as the sibling session commands do.
pub(in crate::wire::routes) fn session_shell_error_response(
    error: SessionShellApplicationError,
) -> Response {
    match error {
        SessionShellApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionShellApplicationError::SessionNotFound(value) => json(StatusCode::NOT_FOUND, &value),
        SessionShellApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
        SessionShellApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}

pub(super) fn session_reconcile_error_response(
    error: SessionReconcileApplicationError,
) -> Response {
    match error {
        SessionReconcileApplicationError::InvalidRequest(value) => {
            json(StatusCode::BAD_REQUEST, &value)
        }
        SessionReconcileApplicationError::SessionNotFound(value) => {
            json(StatusCode::NOT_FOUND, &value)
        }
        SessionReconcileApplicationError::Conflict(value) => json(StatusCode::CONFLICT, &value),
        SessionReconcileApplicationError::Unknown(value) => {
            json(StatusCode::INTERNAL_SERVER_ERROR, &value)
        }
    }
}
