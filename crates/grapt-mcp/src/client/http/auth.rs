//! Credential acquisition is a product-owned port. This transport never opens
//! the credential database, discovers OAuth metadata, or launches a browser.
use super::HttpError;
use crate::client::ReconnectPolicy;
use grapt_types::{McpLoginId, Secret};
use std::{future::Future, pin::Pin, time::Duration};

pub struct BearerLease {
    pub token: Secret<String>,
    pub generation: McpLoginId,
    pub revision: u64,
}
impl std::fmt::Debug for BearerLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BearerLease([REDACTED])")
    }
}
pub type BearerFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<BearerLease>, HttpError>> + Send + 'a>>;
pub trait BearerProvider: Send + Sync {
    /// A revision is supplied only after an explicit HTTP 401. Ambiguous
    /// network outcomes never authorize refreshing and replaying a POST.
    fn acquire(&self, rejected_revision: Option<u64>) -> BearerFuture<'_>;
}

/// The credential phase survives a timed-out exchange and any stream reconnect.
#[derive(Debug, Default)]
pub(crate) struct CredentialState {
    pub(super) rejected_revision: Option<u64>,
    read_pending: bool,
    storage_refused: bool,
}

impl CredentialState {
    pub(super) fn deadline_error(&self, error: HttpError, retry_pending_read: bool) -> HttpError {
        match error {
            HttpError::TimedOut
                if self.storage_refused || (retry_pending_read && self.read_pending) =>
            {
                if self.rejected_revision.is_some() {
                    HttpError::CredentialRefreshStorageUnavailable
                } else {
                    HttpError::CredentialStorageUnavailable
                }
            }
            error => error,
        }
    }
}

/// Only credential reads are retried. A rejected revision stays attached to
/// every attempt to refresh it under the caller's existing exchange deadline.
pub(super) async fn acquire(
    provider: &dyn BearerProvider,
    credentials: &mut CredentialState,
    mut retries: Option<&mut ReconnectPolicy>,
) -> Result<Option<BearerLease>, HttpError> {
    loop {
        credentials.read_pending = true;
        let result = provider.acquire(credentials.rejected_revision).await;
        credentials.read_pending = false;
        credentials.storage_refused =
            matches!(result, Err(HttpError::CredentialStorageUnavailable));
        if !credentials.storage_refused {
            return result;
        }
        let Some(retries) = retries.as_mut() else {
            return result;
        };
        let Ok(delay) = retries.next_delay(Duration::ZERO, None) else {
            return result;
        };
        tokio::time::sleep(delay).await;
    }
}
