use super::super::McpRegistry;
use super::*;
use grapt_mcp::client::oauth::{
    callback::CallbackListener, callback_uri, registration::PublicClient, tokens::TokenGrant,
    AuthorizationFlow, OAuthMetadata,
};
use grapt_store::OsEntropy;
use std::{sync::Weak, time::Duration};
use tokio::sync::OwnedSemaphorePermit;

impl AuthManager {
    pub(crate) async fn login(
        self: &Arc<Self>,
        server: String,
        resource: String,
        id: McpLoginId,
        client: Option<String>,
        scope: Option<String>,
        registry: Weak<McpRegistry>,
    ) -> Result<Secret<String>, AuthError> {
        let permit = self
            .operations
            .clone()
            .try_acquire_owned()
            .map_err(|_| Refused("too many authentication operations"))?;
        let key = Self::key(&server, &resource)?;
        // Fence admission before setup can yield to logout or another login.
        // A later committed revision must never be adopted by this attempt.
        let expected = {
            let _guard = self
                .lock
                .acquire(Duration::from_secs(20))
                .await
                .map_err(|_| Refused("credential transaction busy"))?;
            self.read(&key).await?.revision
        };
        let listener = CallbackListener::bind()
            .await
            .map_err(|_| Refused("callback listener unavailable"))?;
        let discovered = self
            .http()?
            .discover(&resource, Duration::from_secs(30))
            .await
            .map_err(|_| Refused("authorization discovery failed"))?;
        let redirect = callback_uri(&resource, listener.port())
            .map_err(|_| Refused("invalid callback URI"))?;
        let client = match client {
            Some(client) => PublicClient::pre_registered(&client)
                .map_err(|_| Refused("invalid public client ID"))?,
            None => self
                .http()?
                .register(
                    &discovered.authorization,
                    redirect.as_str(),
                    Duration::from_secs(20),
                )
                .await
                .map_err(|_| {
                    Refused("client registration failed; provide a registered public client ID")
                })?,
        };
        let metadata = discovered.authorization;
        let flow = AuthorizationFlow::new(
            metadata.clone(),
            &resource,
            client.client_id().expose(),
            listener.port(),
            OsEntropy::draw_256().map_err(|_| Refused("OS entropy unavailable"))?,
            OsEntropy::draw_256().map_err(|_| Refused("OS entropy unavailable"))?,
            scope.as_deref().or(discovered.scope.as_deref()),
        )
        .map_err(|_| Refused("invalid authorization flow"))?;
        let url = Secret::new(flow.authorization_url().expose().clone());
        self.admit_attempt(&id, &server, &resource)?;
        let pending = PendingLogin {
            listener,
            flow,
            metadata,
            client,
            key,
            expected,
            server,
            resource,
            id,
        };
        tokio::spawn(pending.finish(self.clone(), registry, permit));
        Ok(url)
    }

    /// Record a pending sign-in under its ID, evicting the first settled one in ID order
    /// when the bounded table is full.
    fn admit_attempt(
        &self,
        id: &McpLoginId,
        server: &str,
        resource: &str,
    ) -> Result<(), AuthError> {
        let mut attempts = self
            .attempts
            .lock()
            .map_err(|_| Refused("sign-in status unavailable"))?;
        if attempts.len() >= 16 {
            let old = attempts
                .iter()
                .find(|(_, a)| a.state != LoginState::Pending)
                .map(|(id, _)| id.clone())
                .ok_or(Refused("too many sign-in attempts"))?;
            attempts.remove(&old);
        }
        if attempts.contains_key(id) {
            return Err(Refused("sign-in ID already exists"));
        }
        attempts.insert(
            id.clone(),
            Attempt {
                server: server.to_owned(),
                resource: resource.to_owned(),
                state: LoginState::Pending,
            },
        );
        Ok(())
    }
}

/// An admitted sign-in waiting for its browser callback and token exchange.
struct PendingLogin {
    listener: CallbackListener,
    flow: AuthorizationFlow,
    metadata: OAuthMetadata,
    client: PublicClient,
    key: McpCredentialKey,
    /// The revision fenced at admission; a later commit is never adopted.
    expected: McpCredentialRevision,
    server: String,
    resource: String,
    id: McpLoginId,
}

impl PendingLogin {
    /// Run the exchange in the background and settle the attempt's status.
    async fn finish(
        self,
        manager: Arc<AuthManager>,
        registry: Weak<McpRegistry>,
        permit: OwnedSemaphorePermit,
    ) {
        let _permit = permit;
        let id = self.id.clone();
        let result = self.exchange(&manager, registry).await;
        if let Ok(mut attempts) = manager.attempts.lock() {
            if let Some(attempt) = attempts.get_mut(&id) {
                attempt.state = if result.is_ok() {
                    LoginState::Complete
                } else {
                    LoginState::Failed
                };
            }
        }
    }

    /// Wait for the callback, exchange the code, and commit the credential
    /// against the admitted revision.
    async fn exchange(
        self,
        manager: &AuthManager,
        registry: Weak<McpRegistry>,
    ) -> Result<(), AuthError> {
        let Self {
            listener,
            flow,
            metadata,
            client,
            key,
            expected,
            server,
            resource,
            id,
        } = self;
        let exchange = listener
            .wait(flow, Duration::from_secs(120))
            .await
            .map_err(|_| Refused("authorization callback failed"))?;
        let response = manager
            .http()?
            .token(&metadata, &exchange.form, Duration::from_secs(30))
            .await
            .map_err(|_| Refused("token exchange failed"))?;
        let credential = OAuthCredential::from_response(
            &metadata,
            &resource,
            client.client_id().expose(),
            &response,
            manager.now()?,
            TokenGrant::Login(id),
        )
        .map_err(|_| Refused("invalid token response"))?;
        let _guard = manager
            .lock
            .acquire(Duration::from_secs(20))
            .await
            .map_err(|_| Refused("credential transaction busy"))?;
        let encoded = credential
            .encode()
            .map_err(|_| Refused("credential too large"))?;
        manager.write(&key, expected, Some(encoded)).await?;
        if let Some(registry) = registry.upgrade() {
            registry.retire_server(&server, &resource).await;
        }
        Ok(())
    }
}
