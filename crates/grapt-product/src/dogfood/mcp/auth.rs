//! Product composition for MCP OAuth. The inbox gateway owns database access.
mod login;
mod refresh;

use grapt_mcp::client::{
    oauth::{credential_lock::CredentialLock, http::MetadataHttp, tokens::OAuthCredential},
    BearerLease,
};
use grapt_session::inbox::InboxGateway;
use grapt_store::{
    gateway::WriteFailure,
    mcp_credential::{
        self, McpCredentialKey, McpCredentialReadError, McpCredentialRevision,
        McpCredentialSnapshot,
    },
};
use grapt_types::{ClockAuthority, McpLoginId, Secret};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::sync::{watch, Semaphore};

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub(crate) enum AuthError {
    #[error("MCP authentication failed: {0}")]
    Refused(&'static str),
    #[error("MCP credential storage is unavailable; retry the request")]
    ReadUnavailable,
}
use AuthError::Refused;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginState {
    Pending,
    Complete,
    Failed,
}
struct Attempt {
    server: String,
    resource: String,
    state: LoginState,
}

#[derive(Clone)]
struct RefreshFlight {
    key: McpCredentialKey,
    revision: McpCredentialRevision,
    outcome: watch::Receiver<Option<Result<BearerLease, AuthError>>>,
}

pub(crate) struct AuthManager {
    gateway: InboxGateway,
    clock: Arc<dyn ClockAuthority + Send + Sync>,
    lock: CredentialLock,
    http: std::sync::OnceLock<Result<MetadataHttp, grapt_mcp::client::oauth::http::OAuthHttpError>>,
    operations: Arc<Semaphore>,
    attempts: Mutex<BTreeMap<McpLoginId, Attempt>>,
    refreshes: Mutex<Vec<RefreshFlight>>,
}
impl std::fmt::Debug for AuthManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpAuthManager")
    }
}
impl AuthManager {
    pub(crate) fn new(
        root: &Path,
        gateway: InboxGateway,
        clock: Arc<dyn ClockAuthority + Send + Sync>,
    ) -> Result<Arc<Self>, AuthError> {
        Ok(Arc::new(Self {
            gateway,
            clock,
            lock: CredentialLock::for_profile(root)
                .map_err(|_| Refused("profile lock unavailable"))?,
            http: std::sync::OnceLock::new(),
            operations: Arc::new(Semaphore::new(8)),
            attempts: Mutex::new(BTreeMap::new()),
            refreshes: Mutex::new(Vec::new()),
        }))
    }
    fn http(&self) -> Result<&MetadataHttp, AuthError> {
        self.http
            .get_or_init(MetadataHttp::new)
            .as_ref()
            .map_err(|_| Refused("HTTP client unavailable"))
    }
    fn now(&self) -> Result<u64, AuthError> {
        u64::try_from(self.clock.now().as_millis())
            .map_err(|_| Refused("clock precedes the Unix epoch"))
    }
    async fn read(&self, key: &McpCredentialKey) -> Result<McpCredentialSnapshot, AuthError> {
        let key = key.clone();
        self.gateway
            .read_store(move |store| store.mcp_credential(&key))
            .await
            .map_err(|_| AuthError::ReadUnavailable)?
            .map_err(|error| match error {
                McpCredentialReadError::Corrupt => Refused("stored credential is unreadable"),
                McpCredentialReadError::Sqlite(_) => AuthError::ReadUnavailable,
            })
    }
    async fn write(
        &self,
        key: &McpCredentialKey,
        revision: McpCredentialRevision,
        value: Option<Secret<String>>,
    ) -> Result<McpCredentialSnapshot, AuthError> {
        let key = key.clone();
        self.gateway
            .exclusive(move |inbox| {
                inbox
                    .store_mut()
                    .replace_mcp_credential(&key, revision, value)
            })
            .await
            .map_err(|_| Refused("store unavailable"))?
            .map_err(|_| Refused("credential changed; retry sign-in"))
    }
    fn key(server: &str, resource: &str) -> Result<McpCredentialKey, AuthError> {
        McpCredentialKey::for_server(server, resource)
            .map_err(|_| Refused("invalid server identity"))
    }
    fn decode(snapshot: &McpCredentialSnapshot) -> Result<Option<OAuthCredential>, AuthError> {
        snapshot
            .value
            .as_ref()
            .map(OAuthCredential::decode)
            .transpose()
            .map_err(|_| Refused("stored credential is malformed; sign out first"))
    }
    fn lease(
        snapshot: &McpCredentialSnapshot,
        credential: &OAuthCredential,
    ) -> Result<BearerLease, AuthError> {
        let McpCredentialRevision::Stored(revision) = snapshot.revision else {
            return Err(Refused("credential revision missing"));
        };
        Ok(BearerLease {
            token: Secret::new(credential.access_token().expose().clone()),
            generation: credential.generation().clone(),
            revision,
        })
    }
    pub(crate) async fn logout(&self, server: &str, resource: &str) -> Result<(), AuthError> {
        let key = Self::key(server, resource)?;
        let _guard = self
            .lock
            .acquire(std::time::Duration::from_secs(20))
            .await
            .map_err(|_| Refused("credential transaction busy"))?;
        self.gateway
            .write_full(move |tx| mcp_credential::sign_out_within(tx, &key))
            .await
            .map_err(|error| match error {
                WriteFailure::Gateway(_) => Refused("store unavailable"),
                WriteFailure::Refused(_) => Refused("stored credential could not be signed out"),
            })?
            .notices
            .discard();
        Ok(())
    }
    pub(crate) fn status(
        &self,
        server: &str,
        resource: &str,
        login: &McpLoginId,
    ) -> Result<LoginState, AuthError> {
        let attempts = self
            .attempts
            .lock()
            .map_err(|_| Refused("sign-in status unavailable"))?;
        let attempt = attempts
            .get(login)
            .filter(|a| a.server == server && a.resource == resource)
            .ok_or(Refused("unknown sign-in attempt"))?;
        Ok(attempt.state)
    }
}

#[cfg(test)]
mod tests;
