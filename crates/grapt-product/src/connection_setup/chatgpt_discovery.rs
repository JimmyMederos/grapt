//! Keep each ChatGPT connection's model listing current. The backend filters
//! its listing by the client version a request reports, so a listing fetched
//! by an older build, or more than a day ago, is fetched again in the
//! background after start. Startup never waits on it, but a model selection
//! that misses meanwhile waits for it; a failed fetch keeps the cached listing,
//! and the sign-in is only read: renewal stays with the start and request paths.
use super::*;
use grapt_connections::store::{AuthMethod, Connection, CredentialFormat, Family};
use grapt_login::chatgpt;
use serde_json::{json, Value};
use std::time::Duration;

/// The longest one connection's model discovery may take.
const FETCH_LIMIT: Duration = Duration::from_secs(30);
/// The bound on a stored ChatGPT model listing.
const LISTING_CAP: usize = 4 * 1024 * 1024;

/// What one connection's refresh did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refreshed {
    /// The listing was fetched under this build's client version within a day.
    Current,
    /// A newly fetched listing replaced the cached one.
    Replaced,
}

/// The account's model listing as a connection stores it: the rows it shows
/// and the catalog runs, stamped with when and under which client version it
/// was fetched; and the model a first connection defaults to.
pub(super) fn listing(bytes: &[u8], now: i64) -> Result<(Vec<u8>, String), String> {
    if bytes.len() > LISTING_CAP {
        return Err("ChatGPT model list exceeds its bound".into());
    }
    let mut listing: Value =
        serde_json::from_slice(bytes).map_err(|_| "invalid ChatGPT model list")?;
    let rows = listing["models"]
        .as_array_mut()
        .filter(|rows| rows.len() <= 1024)
        .ok_or("invalid ChatGPT model list")?;
    rows.retain(|row| match row.get("visibility") {
        None => true,
        Some(Value::String(visibility)) => matches!(visibility.as_str(), "list" | "none"),
        _ => false,
    });
    let provider = KeyProvider::from_id("openai")
        .map_err(|error| error.to_string())?
        .ok_or("OpenAI catalog metadata is absent")?;
    let keys: Vec<_> = rows
        .iter()
        .filter_map(|row| row["slug"].as_str().map(|id| json!({"id":id})))
        .collect();
    let known = provider
        .supported_listing(
            &serde_json::to_vec(&json!({"data":keys})).map_err(|_| "invalid ChatGPT model list")?,
        )
        .map_err(|error| error.to_string())?;
    let model = provider
        .default_model(&known)
        .map_err(|error| error.to_string())?;
    let known: Value = serde_json::from_slice(&known).map_err(|_| "invalid ChatGPT model list")?;
    let known = known["data"]
        .as_array()
        .ok_or("invalid ChatGPT model list")?;
    rows.retain(|row| {
        row["slug"]
            .as_str()
            .is_some_and(|slug| known.iter().any(|model| model["id"].as_str() == Some(slug)))
    });
    chatgpt::stamp_discovery(
        listing
            .as_object_mut()
            .ok_or("invalid ChatGPT model list")?,
        now,
    );
    let bytes = serde_json::to_vec(&listing).map_err(|_| "invalid ChatGPT model list")?;
    if bytes.len() > LISTING_CAP {
        return Err("ChatGPT model list exceeds its bound".into());
    }
    Ok((bytes, model))
}

/// Whether this build fetches account listings on its own. Debug and test
/// builds never do, so no test binary reaches a provider unasked.
fn fetches_on_start() -> bool {
    !cfg!(debug_assertions) && !cfg!(test)
}

/// A signed-in ChatGPT connection: its sign-in is vaulted with the account's
/// OAuth state, which discovery reads.
fn signed_in(connection: &Connection) -> bool {
    connection.family == Family::ChatgptCodex
        && connection.method == AuthMethod::OauthDevice
        && matches!(
            connection.credential_format,
            CredentialFormat::VaultedOAuth { .. }
        )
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
                refused.push(reason);
            }
        }
        refused
    }

    async fn refresh_connection(
        &self,
        client: &chatgpt::SignInClient,
        connection: &Connection,
        selected: Option<String>,
    ) -> Result<Refreshed, String> {
        let now = grapt_store::SystemClock.now().as_millis();
        let (root, record) = (self.root.clone(), connection.clone());
        let tokens = tokio::task::spawn_blocking(move || stale_sign_in(&root, &record, now))
            .await
            .map_err(|_| "ChatGPT discovery reader stopped")??;
        let Some(tokens) = tokens else {
            return Ok(Refreshed::Current);
        };
        let endpoint = connection
            .endpoint
            .as_deref()
            .unwrap_or(chatgpt::CODEX_BACKEND);
        if let CredentialFormat::VaultedOAuth { binding } = &connection.credential_format {
            binding
                .check_api(endpoint)
                .map_err(|error| error.to_string())?;
        }
        let raw = tokio::time::timeout(
            FETCH_LIMIT,
            chatgpt::discover_models(client, endpoint, &tokens),
        )
        .await
        .map_err(|_| "ChatGPT model discovery timed out")?
        .map_err(|error| error.to_string())?;
        let (bytes, _) = listing(&raw, now)?;
        if let Some(model) = selected {
            let offered: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid listing")?;
            if !offered["models"].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|row| row["slug"].as_str() == Some(model.as_str()))
            }) {
                return Err(format!(
                    "the account no longer offers the selected model {model}; sign in again or choose another model"
                ));
            }
        }
        let permit = Arc::clone(&self.operations)
            .acquire_owned()
            .await
            .map_err(|_| "connection owner stopped")?;
        let (root, fetched) = (self.root.clone(), connection.clone());
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            Store::open(&root)
                .and_then(|mut store| store.refresh_oauth_listing(&fetched, &bytes))
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|_| "ChatGPT discovery writer stopped")??;
        Ok(Refreshed::Replaced)
    }

    async fn republish_serialized(&self) -> Result<(), String> {
        let permit = Arc::clone(&self.operations)
            .acquire_owned()
            .await
            .map_err(|_| "connection owner stopped")?;
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            owner.republish().map(drop)
        })
        .await
        .map_err(|_| "connection publisher stopped")?
    }
}

/// The connection's current sign-in when its listing needs fetching; `None`
/// while the listing is current. An absent or unreadable listing is refetched.
fn stale_sign_in(
    root: &Path,
    connection: &Connection,
    now: i64,
) -> Result<Option<chatgpt::Tokens>, String> {
    let cached = grapt_login::profile_security::read_owner_only_file(
        &root.join(&connection.discovery_file),
        LISTING_CAP,
    )
    .ok()
    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if cached.is_some_and(|listing| chatgpt::discovery_is_current(&listing, now)) {
        return Ok(None);
    }
    let CredentialFormat::VaultedOAuth { binding } = &connection.credential_format else {
        return Err("the ChatGPT sign-in is not vaulted".into());
    };
    let files = chatgpt::SignInFiles::new(
        connection
            .oauth_file
            .as_deref()
            .ok_or("the ChatGPT sign-in state is absent")?,
        &connection.credential_file,
    )
    .and_then(|files| files.with_vault(connection.id.clone(), binding.clone()))
    .and_then(|files| files.with_generation(connection.credential_version.clone()))
    .map_err(|error| error.to_string())?;
    let tokens = files
        .load(root)
        .map_err(|error| error.to_string())?
        .ok_or("the ChatGPT sign-in is unfinished; sign in again")?;
    if tokens.account != connection.account.as_str() {
        return Err("the ChatGPT sign-in belongs to another account; sign in again".into());
    }
    if tokens.expires_at.as_millis() <= now {
        return Err("the ChatGPT sign-in has expired; it is renewed at the next start".into());
    }
    Ok(Some(tokens))
}

#[cfg(test)]
mod tests;
