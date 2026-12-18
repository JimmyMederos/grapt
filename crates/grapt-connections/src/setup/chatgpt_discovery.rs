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
    /// Its owner decides what renews it: this answer promises nothing.
    #[error("the ChatGPT sign-in has expired")]
    SignInExpired,
    #[error("ChatGPT model discovery timed out")]
    TimedOut,
    #[error("invalid listing")]
    InvalidListing,
    #[error("the account no longer offers the configured model {0}; the working listing is kept; sign in again or choose another model")]
    RequiredModelMissing(String),
    #[error("the account no longer offers reasoning level {variant} for the configured model {model}; the working listing is kept; choose another level")]
    RequiredVariantMissing { model: String, variant: String },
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
    let object = listing
        .as_object_mut()
        .ok_or(ChatGptListingError::InvalidList)?;
    // Retired models and the sign-in's start are Grapt's own record, written
    // after storage. A fetched listing never supplies either.
    for field in crate::store::LOCAL_LISTING_FIELDS {
        object.remove(field);
    }
    chatgpt::stamp_discovery(object, now);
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

/// One model a connection's replacement listing must keep offering: its slug,
/// and the reasoning level the configuration names explicitly, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredModel {
    pub model: String,
    pub variant: Option<String>,
}

/// Fetch a ChatGPT connection's model listing within [`FETCH_LIMIT`], stamp it
/// for storage. The writer validates it against the locked configuration.
pub async fn fetch_listing(
    client: &chatgpt::SignInClient,
    connection: &Connection,
    tokens: &chatgpt::Tokens,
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
    Ok(bytes)
}

/// Whether a stamped listing still offers each required model, and each
/// explicitly configured reasoning level of it.
pub fn require_offered(
    bytes: &[u8],
    required: &[RequiredModel],
) -> Result<(), ChatGptDiscoveryError> {
    if required.is_empty() {
        return Ok(());
    }
    let offered: Value =
        serde_json::from_slice(bytes).map_err(|_| ChatGptDiscoveryError::InvalidListing)?;
    let rows = offered["models"].as_array().map_or(&[][..], Vec::as_slice);
    for wanted in required {
        let Some(row) = rows
            .iter()
            .find(|row| row["slug"].as_str() == Some(wanted.model.as_str()))
        else {
            return Err(ChatGptDiscoveryError::RequiredModelMissing(
                wanted.model.clone(),
            ));
        };
        let Some(variant) = &wanted.variant else {
            continue;
        };
        let levels = row["supported_reasoning_levels"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        if !levels
            .iter()
            .any(|level| level["effort"].as_str() == Some(variant.as_str()))
        {
            return Err(ChatGptDiscoveryError::RequiredVariantMissing {
                model: wanted.model.clone(),
                variant: variant.clone(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{listing, require_offered, ChatGptDiscoveryError, RequiredModel};

    const LISTING: &str = r#"{"models":[
        {"slug":"gpt-5.6","supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
        {"slug":"gpt-5.5","supported_reasoning_levels":[]}]}"#;

    fn required(model: &str, variant: Option<&str>) -> RequiredModel {
        RequiredModel {
            model: model.to_owned(),
            variant: variant.map(str::to_owned),
        }
    }

    #[test]
    fn every_required_model_and_level_must_stay_offered() {
        let bytes = LISTING.as_bytes();
        assert!(require_offered(bytes, &[]).is_ok());
        assert!(require_offered(
            bytes,
            &[required("gpt-5.6", Some("high")), required("gpt-5.5", None)]
        )
        .is_ok());
        assert!(matches!(
            require_offered(bytes, &[required("gpt-5.6", None), required("gpt-4.1", None)]),
            Err(ChatGptDiscoveryError::RequiredModelMissing(model)) if model == "gpt-4.1"
        ));
        assert!(matches!(
            require_offered(bytes, &[required("gpt-5.6", Some("xhigh"))]),
            Err(ChatGptDiscoveryError::RequiredVariantMissing { model, variant })
                if model == "gpt-5.6" && variant == "xhigh"
        ));
        assert!(matches!(
            require_offered(b"{}", &[required("gpt-5.6", None)]),
            Err(ChatGptDiscoveryError::RequiredModelMissing(_))
        ));
    }

    /// The listing an install, a reconnect or a refresh stores never keeps
    /// the fields Grapt authors itself, whatever the fetched document says.
    #[test]
    fn a_fetched_listing_cannot_supply_retired_models_or_a_sign_in_start(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut fetched: serde_json::Value = serde_json::from_str(LISTING)?;
        fetched[crate::store::RETIRED_FIELD] = serde_json::json!(["gpt-5-old"]);
        fetched[crate::store::SIGNED_IN_FIELD] = serde_json::json!(0);
        let (stored, _) = listing(&serde_json::to_vec(&fetched)?, 7)?;
        let stored: serde_json::Value = serde_json::from_slice(&stored)?;
        for field in crate::store::LOCAL_LISTING_FIELDS {
            assert!(stored.get(field).is_none(), "{field} was kept");
        }
        assert_eq!(stored[grapt_login::chatgpt::FETCHED_AT_FIELD], 7);
        Ok(())
    }
}
