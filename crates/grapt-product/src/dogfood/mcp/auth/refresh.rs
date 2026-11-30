use super::*;
use grapt_mcp::client::{oauth::tokens::TokenGrant, BearerFuture, BearerProvider, HttpError};
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;

struct ServerBearer {
    manager: Arc<AuthManager>,
    server: String,
    resource: String,
}
impl BearerProvider for ServerBearer {
    fn acquire(&self, rejected_revision: Option<u64>) -> BearerFuture<'_> {
        Box::pin(async move {
            self.manager
                .access(&self.server, &self.resource, rejected_revision)
                .await
                .map_err(|error| match error {
                    AuthError::ReadUnavailable => HttpError::CredentialStorageUnavailable,
                    Refused(_) => HttpError::Authentication,
                })
        })
    }
}

struct RefreshRegistration {
    manager: Arc<AuthManager>,
    key: McpCredentialKey,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for RefreshRegistration {
    fn drop(&mut self) {
        if let Ok(mut refreshes) = self.manager.refreshes.lock() {
            refreshes.retain(|flight| flight.key != self.key);
            // Admission sees the vacant key and returned slot together.
            drop(self.permit.take());
        }
    }
}

impl AuthManager {
    pub(crate) fn bearer(
        self: &Arc<Self>,
        server: &str,
        resource: &str,
    ) -> Arc<dyn BearerProvider> {
        Arc::new(ServerBearer {
            manager: self.clone(),
            server: server.to_owned(),
            resource: resource.to_owned(),
        })
    }
    async fn access(
        self: &Arc<Self>,
        server: &str,
        resource: &str,
        rejected: Option<u64>,
    ) -> Result<Option<BearerLease>, AuthError> {
        let key = Self::key(server, resource)?;
        let (revision, generation) = {
            let observed = self.read(&key).await?;
            let Some(credential) = Self::decode(&observed)? else {
                return Ok(None);
            };
            credential
                .check_request(resource, None)
                .map_err(|_| Refused("credential resource changed"))?;
            let rejected_current = matches!(observed.revision, McpCredentialRevision::Stored(revision) if Some(revision) == rejected);
            if !rejected_current && !credential.needs_refresh(self.now()?) {
                return Self::lease(&observed, &credential).map(Some);
            }
            (observed.revision, credential.generation().clone())
        };
        loop {
            let mut flight = self.refresh_flight(&key, resource, revision, &generation)?;
            let outcome = flight.outcome.wait_for(Option::is_some).await;
            if flight.revision != revision {
                // A different revision needs its own check under the profile lock.
                continue;
            }
            let outcome = outcome.map_err(|_| Refused("credential refresh task failed"))?;
            return match outcome.as_ref() {
                Some(Ok(lease)) => Ok(Some(BearerLease {
                    token: Secret::new(lease.token.expose().clone()),
                    generation: lease.generation.clone(),
                    revision: lease.revision,
                })),
                Some(Err(error)) => Err(*error),
                None => Err(Refused("credential refresh result unavailable")),
            };
        }
    }

    fn refresh_flight(
        self: &Arc<Self>,
        key: &McpCredentialKey,
        resource: &str,
        revision: McpCredentialRevision,
        generation: &McpLoginId,
    ) -> Result<RefreshFlight, AuthError> {
        let mut refreshes = self
            .refreshes
            .lock()
            .map_err(|_| Refused("credential refresh admission unavailable"))?;
        if let Some(flight) = refreshes.iter().find(|flight| flight.key == *key) {
            return Ok(flight.clone());
        }
        let permit = self
            .operations
            .clone()
            .try_acquire_owned()
            .map_err(|_| Refused("too many authentication operations"))?;
        let (completed, outcome) = watch::channel(None);
        let flight = RefreshFlight {
            key: key.clone(),
            revision,
            outcome,
        };
        refreshes.push(flight.clone());
        let registration = RefreshRegistration {
            manager: Arc::clone(self),
            key: key.clone(),
            permit: Some(permit),
        };
        drop(refreshes);

        let resource = resource.to_owned();
        let generation = generation.clone();
        // Rotation and its commit belong to this task, even if the HTTP caller
        // cancels. Dropping a token response before persistence loses refresh
        // tokens on servers which rotate them on every use.
        tokio::spawn(async move {
            let outcome = registration
                .manager
                .refresh(&registration.key, &resource, revision, &generation)
                .await;
            drop(registration);
            let _ = completed.send_replace(Some(outcome));
        });
        Ok(flight)
    }

    async fn refresh(
        &self,
        key: &McpCredentialKey,
        resource: &str,
        revision: McpCredentialRevision,
        generation: &McpLoginId,
    ) -> Result<BearerLease, AuthError> {
        let _guard = self
            .lock
            .acquire(Duration::from_secs(20))
            .await
            .map_err(|_| Refused("credential transaction busy"))?;
        let current = self.read(key).await?;
        let next = Self::decode(&current)?.ok_or(Refused("signed out"))?;
        next.check_request(resource, None)
            .map_err(|_| Refused("credential resource changed"))?;
        if next.generation() != generation {
            return Err(Refused("sign-in generation changed"));
        }
        if current.revision != revision {
            return Self::lease(&current, &next);
        }
        let discovered = self
            .http()?
            .discover(resource, Duration::from_secs(30))
            .await
            .map_err(|_| Refused("authorization discovery failed"))?;
        let form = next
            .refresh_form(
                &discovered.authorization,
                resource,
                next.client_id().expose(),
            )
            .map_err(|_| Refused("sign in again"))?;
        let response = match self
            .http()?
            .token(&discovered.authorization, &form, Duration::from_secs(30))
            .await
        {
            Ok(response) => response,
            Err(grapt_mcp::client::oauth::http::OAuthHttpError::TokenRejected) => {
                // Only a conclusive rejection retires the exact revision
                // held by this transaction. Network uncertainty does not.
                self.write(key, current.revision, None).await?;
                return Err(Refused("refresh rejected; sign in again"));
            }
            Err(_) => return Err(Refused("refresh failed; sign in again")),
        };
        let refreshed = OAuthCredential::from_response(
            &discovered.authorization,
            resource,
            next.client_id().expose(),
            &response,
            self.now()?,
            TokenGrant::Refresh(&next),
        )
        .map_err(|_| Refused("invalid token response"))?;
        let encoded = refreshed
            .encode()
            .map_err(|_| Refused("credential too large"))?;
        let stored = self.write(key, current.revision, Some(encoded)).await?;
        Self::lease(&stored, &refreshed)
    }
}
