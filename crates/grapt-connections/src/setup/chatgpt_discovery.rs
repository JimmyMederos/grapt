//! ChatGPT account model discovery: filtering, stamping, freshness checks,
//! and bounded remote fetches.

use crate::catalog::{CatalogError, KeyProvider};
use crate::store::{AuthMethod, Connection, CredentialFormat, Family};
use grapt_login::chatgpt;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

/// The longest one connection's model discovery may take.
pub const FETCH_LIMIT: Duration = Duration::from_secs(30);
/// The bound on a stored ChatGPT model listing.
pub const LISTING_CAP: usize = 4 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ChatGptListingError {
    #[error("ChatGPT model list exceeds its bound")]
    ExceedsBound,
    #[error("invalid ChatGPT model list")]
    InvalidList,
    #[error("OpenAI catalog metadata is absent")]
    MissingOpenAiCatalog,
    #[error("{0}")]
    Catalog(#[from] CatalogError),
}

#[derive(Debug, thiserror::Error)]
pub enum ChatGptDiscoveryError {
    #[error("the ChatGPT sign-in is not vaulted")]
    SignInNotVaulted,
    #[error("the ChatGPT sign-in state is absent")]
    SignInStateAbsent,
    #[error("the ChatGPT sign-in is unfinished; sign in again")]
    SignInUnfinished,
    #[error("the ChatGPT sign-in belongs to another account; sign in again")]
    AccountMismatch,
    #[error("the ChatGPT sign-in has expired; it is renewed at the next start")]
    SignInExpired,
    #[error("ChatGPT model discovery timed out")]
    TimedOut,
    #[error("invalid listing")]
    InvalidListing,
    #[error("the account no longer offers the selected model {0}; sign in again or choose another model")]
    SelectedModelMissing(String),
    #[error("{0}")]
    SignIn(#[from] chatgpt::SignInError),
    #[error("{0}")]
    Binding(#[from] grapt_login::vault::VaultError),
    #[error("{0}")]
    Listing(#[from] ChatGptListingError),
}

/// The account's model listing as a connection stores it: the rows it shows
/// and the catalog runs, stamped with when and under which client version it
/// was fetched; and the model a first connection defaults to.
pub fn listing(bytes: &[u8], now: i64) -> Result<(Vec<u8>, String), ChatGptListingError> {
    if bytes.len() > LISTING_CAP {
        return Err(ChatGptListingError::ExceedsBound);
    }
    let mut listing: Value =
        serde_json::from_slice(bytes).map_err(|_| ChatGptListingError::InvalidList)?;
    let rows = listing["models"]
        .as_array_mut()
        .filter(|rows| rows.len() <= 1024)
        .ok_or(ChatGptListingError::InvalidList)?;
    rows.retain(|row| match row.get("visibility") {
        None => true,
        Some(Value::String(visibility)) => matches!(visibility.as_str(), "list" | "none"),
        _ => false,
    });
    let provider =
        KeyProvider::from_id("openai")?.ok_or(ChatGptListingError::MissingOpenAiCatalog)?;
    let keys: Vec<_> = rows
        .iter()
        .filter_map(|row| row["slug"].as_str().map(|id| json!({"id":id})))
        .collect();
    let known = provider.supported_listing(
        &serde_json::to_vec(&json!({"data":keys})).map_err(|_| ChatGptListingError::InvalidList)?,
    )?;
    let model = provider.default_model(&known)?;
    let known: Value =
        serde_json::from_slice(&known).map_err(|_| ChatGptListingError::InvalidList)?;
    let known = known["data"]
        .as_array()
        .ok_or(ChatGptListingError::InvalidList)?;
    rows.retain(|row| {
        row["slug"]
            .as_str()
            .is_some_and(|slug| known.iter().any(|model| model["id"].as_str() == Some(slug)))
    });
    chatgpt::stamp_discovery(
        listing
            .as_object_mut()
            .ok_or(ChatGptListingError::InvalidList)?,
        now,
    );
    let bytes = serde_json::to_vec(&listing).map_err(|_| ChatGptListingError::InvalidList)?;
    if bytes.len() > LISTING_CAP {
        return Err(ChatGptListingError::ExceedsBound);
    }
    Ok((bytes, model))
}

/// A signed-in ChatGPT connection: its sign-in is vaulted with the account's
/// OAuth state, which discovery reads.
pub fn signed_in(connection: &Connection) -> bool {
    connection.family == Family::ChatgptCodex
        && connection.method == AuthMethod::OauthDevice
        && matches!(
            connection.credential_format,
            CredentialFormat::VaultedOAuth { .. }
        )
}

/// The connection's current sign-in when its listing needs fetching; `None`
/// while the listing is current. An absent or unreadable listing is refetched.
pub fn stale_sign_in(
    root: &Path,
    connection: &Connection,
    now: i64,
) -> Result<Option<chatgpt::Tokens>, ChatGptDiscoveryError> {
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
        return Err(ChatGptDiscoveryError::SignInNotVaulted);
    };
    let files = chatgpt::SignInFiles::new(
        connection
            .oauth_file
            .as_deref()
            .ok_or(ChatGptDiscoveryError::SignInStateAbsent)?,
        &connection.credential_file,
    )
    .and_then(|files| files.with_vault(connection.id.clone(), binding.clone()))
    .and_then(|files| files.with_generation(connection.credential_version.clone()))?;
    let tokens = files
        .load(root)?
        .ok_or(ChatGptDiscoveryError::SignInUnfinished)?;
    if tokens.account != connection.account.as_str() {
        return Err(ChatGptDiscoveryError::AccountMismatch);
    }
    if tokens.expires_at.as_millis() <= now {
        return Err(ChatGptDiscoveryError::SignInExpired);
    }
    Ok(Some(tokens))
}

/// Fetch a ChatGPT connection's model listing within [`FETCH_LIMIT`], stamp it
/// for storage, and confirm any `selected` default model is still offered.
pub async fn fetch_and_validate_listing(
    client: &chatgpt::SignInClient,
    connection: &Connection,
    tokens: &chatgpt::Tokens,
    selected: Option<&str>,
    now: i64,
) -> Result<Vec<u8>, ChatGptDiscoveryError> {
    let endpoint = connection
        .endpoint
        .as_deref()
        .unwrap_or(chatgpt::CODEX_BACKEND);
    if let CredentialFormat::VaultedOAuth { binding } = &connection.credential_format {
        binding.check_api(endpoint)?;
    }
    let raw = tokio::time::timeout(
        FETCH_LIMIT,
        chatgpt::discover_models(client, endpoint, tokens),
    )
    .await
    .map_err(|_| ChatGptDiscoveryError::TimedOut)??;
    let (bytes, _) = listing(&raw, now)?;
    if let Some(model) = selected {
        let offered: Value =
            serde_json::from_slice(&bytes).map_err(|_| ChatGptDiscoveryError::InvalidListing)?;
        if !offered["models"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["slug"].as_str() == Some(model)))
        {
            return Err(ChatGptDiscoveryError::SelectedModelMissing(
                model.to_owned(),
            ));
        }
    }
    Ok(bytes)
}
