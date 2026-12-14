//! Process-only endpoint and credential construction; no service discovery.

use super::{ApiClient, ApiClientError, ClientEndpoint};
use crate::CliLimits;
use grapt_client::api::{EVENT_IDLE_ALLOWANCE, REQUEST_ALLOWANCE};

impl ApiClient {
    /// Hands the child back on refusal for explicit bounded kill and reap.
    #[allow(clippy::result_large_err)] // matches from_embedded's owned-child cleanup
    pub(crate) fn from_ephemeral(
        endpoint: &str,
        pid: u32,
        username: String,
        secret: String,
        child: tokio::process::Child,
        limits: CliLimits,
    ) -> Result<Self, (ApiClientError, tokio::process::Child)> {
        let build = || {
            let expected = child.id().ok_or(ApiClientError::MissingChildPid)?;
            if expected != pid {
                return Err(ApiClientError::EmbeddedOwnerMismatch {
                    expected,
                    found: pid,
                });
            }
            if username.is_empty()
                || username.contains(':')
                || username.chars().any(char::is_control)
                || secret.is_empty()
                || secret.chars().any(char::is_control)
            {
                return Err(ApiClientError::Decode);
            }
            let endpoint = ClientEndpoint::attributed_loopback(endpoint)?;
            Self::loopback_within(
                endpoint,
                Some((&username, &secret)),
                limits,
                REQUEST_ALLOWANCE,
                EVENT_IDLE_ALLOWANCE,
            )
        };
        match build() {
            Ok(client) => Ok(client.owning(child)),
            Err(error) => Err((error, child)),
        }
    }
}
