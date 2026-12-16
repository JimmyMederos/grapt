//! Keep each ChatGPT connection's model listing current. The backend filters
//! its listing by the client version a request reports, so a listing fetched
//! by an older build, or more than a day ago, is fetched again in the
//! background after start. Startup never waits on it, but a model selection
//! that misses meanwhile waits for it; a failed fetch keeps the cached listing,
//! and the sign-in is only read: renewal stays with the start and request paths.
use super::*;
use grapt_connections::setup::chatgpt_discovery::{
    fetch_and_validate_listing, signed_in, stale_sign_in, ChatGptDiscoveryError,
};
use grapt_connections::store::Connection;
use grapt_login::chatgpt;

/// What one connection's refresh did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refreshed {
    /// The listing was fetched under this build's client version within a day.
    Current,
    /// A newly fetched listing replaced the cached one.
    Replaced,
}

#[derive(Debug, thiserror::Error)]
enum ChatGptRefreshError {
    #[error("ChatGPT discovery reader stopped")]
    ReaderStopped,
    #[error("ChatGPT discovery writer stopped")]
    WriterStopped,
    #[error("connection owner stopped")]
    OwnerStopped,
    #[error("connection publisher stopped")]
    PublisherStopped,
    #[error("{0}")]
    Discovery(#[from] ChatGptDiscoveryError),
    #[error("{0}")]
    Store(#[from] std::io::Error),
    #[error("{0}")]
    Republish(#[from] super::catalog_refresh::RepublishError),
}

/// Whether this build fetches account listings on its own. Debug and test
/// builds never do, so no test binary reaches a provider unasked.
fn fetches_on_start() -> bool {
    !cfg!(debug_assertions) && !cfg!(test)
}

impl ConnectionSetup {
    /// Begin one background refresh of stale ChatGPT listings on `runtime`;
    /// the task, when this build fetches at all.
    pub(crate) fn start_chatgpt_discovery_refresh(
        self: &Arc<Self>,
        runtime: &tokio::runtime::Handle,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if !self.activate || !fetches_on_start() {
            return None;
        }
        // Announced before the task exists, so a selection made right after
        // start waits for the models this refresh may add.
        let announced = self
            .application()
            .map(|application| application.providers.begin_refresh());
        let owner = Arc::clone(self);
        Some(runtime.spawn(async move {
            let _announced = announced;
            let client = match chatgpt::production_client() {
                Ok(client) => client,
                Err(error) => {
                    crate::diagnostics::report(format!(
                        "ChatGPT model discovery refresh skipped: {error}"
                    ));
                    return;
                }
            };
            for refused in owner.refresh_chatgpt_discovery(&client).await {
                crate::diagnostics::report(format!(
                    "ChatGPT model discovery refresh skipped: {refused}"
                ));
            }
        }))
    }

    /// Fetch every stale ChatGPT listing through `client`, then republish once
    /// if any was replaced. Returns why each refused connection kept its cache.
    pub(super) async fn refresh_chatgpt_discovery(
        &self,
        client: &chatgpt::SignInClient,
    ) -> Vec<String> {
        let root = self.root.clone();
        let records = match tokio::task::spawn_blocking(move || Store::read_snapshot(&root)).await {
            Ok(Ok(Some(records))) => records,
            Ok(Ok(None)) => return Vec::new(),
            Ok(Err(error)) => return vec![error.to_string()],
            Err(_) => return vec!["connection reader stopped".into()],
        };
        let mut refused = Vec::new();
        let mut replaced = false;
        for connection in records
            .connections
            .iter()
            .filter(|record| signed_in(record))
        {
            let selected = records
                .default_model
                .as_ref()
                .filter(|selected| selected.provider == connection.id)
                .map(|selected| selected.model.as_str().to_owned());
            match self.refresh_connection(client, connection, selected).await {
                Ok(Refreshed::Replaced) => replaced = true,
                Ok(Refreshed::Current) => {}
                Err(reason) => refused.push(format!("{}: {reason}", connection.id.as_str())),
            }
        }
        if replaced {
            if let Err(reason) = self.republish_serialized().await {
                refused.push(reason.to_string());
            }
        }
        refused
    }

    async fn refresh_connection(
        &self,
        client: &chatgpt::SignInClient,
        connection: &Connection,
        selected: Option<String>,
    ) -> Result<Refreshed, ChatGptRefreshError> {
        let now = grapt_store::SystemClock.now().as_millis();
        let (root, record) = (self.root.clone(), connection.clone());
        let tokens = tokio::task::spawn_blocking(move || stale_sign_in(&root, &record, now))
            .await
            .map_err(|_| ChatGptRefreshError::ReaderStopped)??;
        let Some(tokens) = tokens else {
            return Ok(Refreshed::Current);
        };
        let bytes =
            fetch_and_validate_listing(client, connection, &tokens, selected.as_deref(), now)
                .await?;
        let permit = Arc::clone(&self.operations)
            .acquire_owned()
            .await
            .map_err(|_| ChatGptRefreshError::OwnerStopped)?;
        let (root, fetched) = (self.root.clone(), connection.clone());
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            Store::open(&root)
                .and_then(|mut store| store.refresh_oauth_listing(&fetched, &bytes))
                .map_err(ChatGptRefreshError::Store)
        })
        .await
        .map_err(|_| ChatGptRefreshError::WriterStopped)??;
        Ok(Refreshed::Replaced)
    }

    async fn republish_serialized(&self) -> Result<(), ChatGptRefreshError> {
        let permit = Arc::clone(&self.operations)
            .acquire_owned()
            .await
            .map_err(|_| ChatGptRefreshError::OwnerStopped)?;
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            owner
                .republish()
                .map(drop)
                .map_err(ChatGptRefreshError::from)
        })
        .await
        .map_err(|_| ChatGptRefreshError::PublisherStopped)?
    }
}

#[cfg(test)]
mod tests;
