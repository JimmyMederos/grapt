//! The product a service names on its health route, checked the same way by
//! every connection that pins one.
use grapt_api::ProductHealth;

use crate::transport::{TransportError, WireResponse};

/// The most bytes a health answer may carry.
pub(crate) const HEALTH_BYTES: usize = 4_096;

/// The product `response` names. Any status but 200, or a body that is not a
/// product identity, is refused.
pub(crate) fn observed(response: WireResponse) -> Result<ProductHealth, TransportError> {
    if response.status != 200 {
        return Err(TransportError::Io {
            reason: format!(
                "product authentication/health returned {}; repair the profile or restart the product",
                response.status
            ),
        });
    }
    serde_json::from_slice(&response.body).map_err(|_| TransportError::Io {
        reason: "product health DTO is invalid".into(),
    })
}

/// A recovery's check of the pinned product: an outage status is retried as
/// one, and any other answer must name `expected`.
pub(crate) fn recheck(
    expected: &ProductHealth,
    response: WireResponse,
) -> Result<(), TransportError> {
    if matches!(response.status, 408 | 429 | 500 | 502 | 503 | 504) {
        return Err(TransportError::Status {
            status: response.status,
        });
    }
    verify(expected, response)
}

/// Refuse `response` unless it names `expected`.
pub(crate) fn verify(
    expected: &ProductHealth,
    response: WireResponse,
) -> Result<(), TransportError> {
    if !expected.matches_identity(&observed(response)?) {
        return Err(TransportError::Io {
            reason: "endpoint belongs to a different product; restart the terminal".into(),
        });
    }
    Ok(())
}
