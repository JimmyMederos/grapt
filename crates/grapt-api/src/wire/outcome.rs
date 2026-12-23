//! The application boundary's typed outcomes, one variant per answer a route owes,
//! and the future and unavailable refusal every application port returns.
//!
//! Every port (the application, capture, host control, session snapshots and
//! integrations) and every route answers in this vocabulary, so it sits below
//! all of them. It is a vocabulary, not behaviour: naming each outcome here keeps
//! the port files about their contracts, and makes the set of things a route may
//! answer visible in one place. A busy reader is `Busy`, not a bad request, and that
//! distinction is only legible where the whole vocabulary sits together.

use std::future::Future;
use std::pin::Pin;

use crate::wire::{
    ConflictErrorDto, DtoString, FormAlreadySettledErrorDto, FormInvalidAnswerErrorDto,
    FormNotFoundErrorDto, InvalidCursorErrorDto, InvalidRequestErrorDto, InvalidRequestErrorDtoTag,
    MessageNotFoundErrorDto, PermissionNotFoundErrorDto, PermissionNotLiveErrorDto,
    SessionNotFoundErrorDto, UnknownErrorDto,
};

pub type ApplicationFuture<T, E> = Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'static>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplicationUnavailable {
    service: &'static str,
}

impl ApplicationUnavailable {
    pub fn try_new(service: &'static str) -> Result<Self, ApplicationUnavailableError> {
        if service.is_empty() {
            return Err(ApplicationUnavailableError::Empty);
        }
        if service.len() > 128 {
            return Err(ApplicationUnavailableError::TooLong);
        }
        Ok(Self { service })
    }

    pub fn service(self) -> &'static str {
        self.service
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplicationUnavailableError {
    Empty,
    TooLong,
}

#[derive(Debug)]
pub enum CatalogApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    Unavailable(ApplicationUnavailable),
}

#[derive(Debug)]
pub enum SessionListApplicationError {
    Unavailable,
    InvalidRequest(InvalidRequestErrorDto),
    InvalidCursor(InvalidCursorErrorDto),
}

#[derive(Debug)]
pub enum SessionLookupApplicationError {
    Unavailable,
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
}

/// The active-session read's typed outcomes.
///
/// A busy reader is not a bad request: it is a transient capacity wait, and it is
/// a distinct variant so no caller can turn it into a 400 by falling back to the
/// only error type it had. Phase 1's typed-outcome move names this shape.
#[derive(Debug)]
pub enum SessionActiveApplicationError {
    /// Reading the active session did not finish inside its reader-wait bound.
    Busy,
    /// The request itself was unacceptable.
    InvalidRequest(InvalidRequestErrorDto),
}

/// Session creation's typed outcomes.
///
/// A full writer queue is a transient capacity wait, never a bad request, so a
/// caller can retry it without matching a message.
#[derive(Debug)]
pub enum SessionCreateApplicationError {
    /// The writer could not take the create; nothing was committed. Retry.
    Unavailable,
    /// The request itself was unacceptable, or its outcome is named in the message.
    InvalidRequest(InvalidRequestErrorDto),
}

pub(crate) fn sandbox_worktree_config_unsupported() -> SessionLookupApplicationError {
    SessionLookupApplicationError::InvalidRequest(InvalidRequestErrorDto::new(
        grapt_schema::Required::new(InvalidRequestErrorDtoTag::InvalidRequestError),
        grapt_schema::Required::new(
            DtoString::try_new("sandbox worktree configuration is unsupported").unwrap_or_default(),
        ),
        grapt_schema::OptionalNullable::absent(),
        grapt_schema::OptionalNullable::absent(),
    ))
}

pub(crate) fn usage_days_unsupported() -> InvalidRequestErrorDto {
    InvalidRequestErrorDto::new(
        grapt_schema::Required::new(InvalidRequestErrorDtoTag::InvalidRequestError),
        grapt_schema::Required::new(
            DtoString::try_new("this host keeps no local usage history").unwrap_or_default(),
        ),
        grapt_schema::OptionalNullable::absent(),
        grapt_schema::OptionalNullable::absent(),
    )
}

#[derive(Debug)]
pub enum SessionMessagesApplicationError {
    Unavailable,
    InvalidRequest(InvalidRequestErrorDto),
    InvalidCursor(InvalidCursorErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    Unknown(UnknownErrorDto),
}

#[derive(Debug)]
pub enum SessionMessageApplicationError {
    Unavailable,
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    MessageNotFound(MessageNotFoundErrorDto),
    Unknown(UnknownErrorDto),
}

#[derive(Debug)]
pub enum SessionPromptApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    Conflict(ConflictErrorDto),
}

/// `session.compact` admits exactly this refusal set: a body that does
/// not decode, an unknown Session, and a request that conflicts (an id
/// already used for another input, or a compaction that already ran).
#[derive(Debug)]
pub enum SessionCompactApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    Conflict(ConflictErrorDto),
}

#[derive(Debug)]
pub enum SessionRewindApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    Conflict(ConflictErrorDto),
    Unknown(UnknownErrorDto),
}
#[derive(Debug)]
pub enum SessionUndoApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    Conflict(ConflictErrorDto),
    Unknown(UnknownErrorDto),
}
/// `session.shell` refuses a command that does not decode, an unknown
/// Session, and a Session that is busy with a turn; a run the service could
/// not start or record is unknown.
#[derive(Debug)]
pub enum SessionShellApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    Conflict(ConflictErrorDto),
    Unknown(UnknownErrorDto),
}
/// `session.reconcile` refuses a body that does not decode, an unknown
/// Session, and a Session that is not idle; a failed commit is unknown.
#[derive(Debug)]
pub enum SessionReconcileApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    Conflict(ConflictErrorDto),
    Unknown(UnknownErrorDto),
}

// The frozen form routes admit different domain refusals. Cancel has no answer
// to validate, and create cannot report the new form missing. Unavailable work
// is retryable. An uncertain write carries a message explaining what to check.

#[derive(Debug)]
pub enum FormCreateApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    Conflict(ConflictErrorDto),
    Unavailable,
    Unknown(UnknownErrorDto),
}

#[derive(Debug)]
pub enum FormLookupApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    FormNotFound(FormNotFoundErrorDto),
    Unavailable,
}

#[derive(Debug)]
pub enum FormReplyApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    FormNotFound(FormNotFoundErrorDto),
    FormAlreadySettled(FormAlreadySettledErrorDto),
    FormInvalidAnswer(FormInvalidAnswerErrorDto),
    Unavailable,
    Unknown(UnknownErrorDto),
}

#[derive(Debug)]
pub enum FormCancelApplicationError {
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    FormNotFound(FormNotFoundErrorDto),
    FormAlreadySettled(FormAlreadySettledErrorDto),
    Unavailable,
    Unknown(UnknownErrorDto),
}

#[derive(Debug)]
pub enum PermissionApplicationError {
    /// Reading permissions did not get a reader inside its wait. Retry.
    Busy,
    InvalidRequest(InvalidRequestErrorDto),
    SessionNotFound(SessionNotFoundErrorDto),
    PermissionNotFound(PermissionNotFoundErrorDto),
    PermissionNotLive(PermissionNotLiveErrorDto),
    Unavailable(ApplicationUnavailable),
    Unknown(UnknownErrorDto),
}
