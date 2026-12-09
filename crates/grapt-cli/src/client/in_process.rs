//! Translate local host outcomes into CLI status and diagnostics.
use grapt_api::LocalError;
use http::StatusCode;

use super::ApiClientError;

pub(super) fn status_error(status: u16) -> ApiClientError {
    match StatusCode::from_u16(status) {
        Ok(status) => ApiClientError::Status(status),
        Err(_) => ApiClientError::Decode,
    }
}

/// A refusal past its bound or unreadable is still the refusal; a success
/// past its bound is a response too large to read.
pub(super) fn refused(error: LocalError) -> ApiClientError {
    match error {
        LocalError::RefusalUnread { status, source } => match StatusCode::from_u16(status) {
            Ok(status) => ApiClientError::LocalStatus {
                status,
                source: *source,
            },
            Err(_) => ApiClientError::Decode,
        },
        LocalError::TooLarge { status, .. } if !(200..300).contains(&status) => {
            status_error(status)
        }
        LocalError::TooLarge { bound, .. } => ApiClientError::ResponseTooLarge { maximum: bound },
        other => ApiClientError::Local(other),
    }
}

#[cfg(test)]
mod tests;
