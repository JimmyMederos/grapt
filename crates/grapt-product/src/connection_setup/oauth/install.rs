//! ChatGPT publishes through the shared vault, approval and live generation.
use super::*;
use crate::connection_setup::{
    chatgpt_discovery::ChatGptListingError, install::PublishGenerationError,
};
use grapt_connections::store::{
    next_key_files, AuthMethod, Connection, CredentialFormat, DefaultModel, Family,
};
use grapt_login::vault::{ApiDestination, DestinationBinding, OAuthRefreshDestination, VaultError};
use grapt_types::{AccountId, CredentialVersion, ModelId, ModelRouteId, PolicyVersion, ProviderId};

#[derive(Debug, thiserror::Error)]
pub(super) enum OauthInstallError {
    #[error("invalid ChatGPT connection identity")]
    InvalidIdentity,
    #[error("multiple ChatGPT connections exist; select one with --id")]
    MultipleConnections,
    #[error("invalid default model")]
    InvalidDefaultModel,
    #[error("invalid replacement model")]
    InvalidReplacementModel,
    #[error("invalid ChatGPT model list")]
    InvalidModelList,
    #[error("profile protection is unavailable")]
    ProtectionUnavailable,
    #[error("connections are being changed; retry shortly")]
    Busy,
    #[error("connections changed during sign-in; try again")]
    ConnectionsChanged,
    #[error("connection metadata must be initialized before connecting")]
    MetadataNotInitialized,
    #[error("ChatGPT connection identity is already used by another integration")]
    IdentityInUse,
    #[error("connection identity is unavailable")]
    IdentityUnavailable,
    #[error("invalid OpenAI provider identity")]
    InvalidProviderIdentity,
    #[error("invalid ChatGPT account identity")]
    InvalidAccountIdentity,
    #[error("invalid ChatGPT route")]
    InvalidRoute,
    #[error("invalid credential version")]
    InvalidCredentialVersion,
    #[error("invalid connection policy")]
    InvalidConnectionPolicy,
    #[error("{0}")]
    Store(#[from] std::io::Error),
    #[error("{0}")]
    Listing(#[from] ChatGptListingError),
    #[error("{0}")]
    Vault(#[from] VaultError),
    #[error("{0}")]
    Publish(#[from] PublishGenerationError),
}

/// The connection a ChatGPT sign-in installs: the named target, else the one
/// existing ChatGPT connection, else a new `chatgpt` identity.
fn chatgpt_identity(
    records: &Connections,
    target: Option<DtoString>,
) -> Result<ProviderId, OauthInstallError> {
    if let Some(target) = target {
        return ProviderId::new(target.into_string()).ok_or(OauthInstallError::InvalidIdentity);
    }
    let mut existing = records
        .connections
        .iter()
        .filter(|record| record.family == Family::ChatgptCodex);
    let selected = existing.next().map(|record| record.id.clone());
    if existing.next().is_some() {
        return Err(OauthInstallError::MultipleConnections);
    }
    selected
        .or_else(|| ProviderId::new("chatgpt"))
        .ok_or(OauthInstallError::InvalidIdentity)
}

/// Make `model` the default for a first connection, or replace a default on
/// this connection that the new listing no longer offers.
fn select_default_model(
    records: &mut Connections,
    id: &ProviderId,
    listing: &[u8],
    model: String,
) -> Result<(), OauthInstallError> {
    if records.connections.len() == 1 && records.default_model.is_none() {
        records.default_model = Some(DefaultModel {
            provider: id.clone(),
            model: ModelId::new(&model).ok_or(OauthInstallError::InvalidDefaultModel)?,
            variant: None,
        });
    } else if let Some(selected) = records
        .default_model
        .as_mut()
        .filter(|selected| selected.provider == *id)
    {
        let listing: serde_json::Value =
            serde_json::from_slice(listing).map_err(|_| OauthInstallError::InvalidModelList)?;
        if !listing["models"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["slug"].as_str() == Some(selected.model.as_str()))
        }) {
            selected.model =
                ModelId::new(model).ok_or(OauthInstallError::InvalidReplacementModel)?;
            selected.variant = None;
        }
    }
    Ok(())
}

pub(super) struct OauthInstallRequest<'a> {
    pub(super) before: Option<Connections>,
    pub(super) target: Option<DtoString>,
    pub(super) label: String,
    pub(super) issuer: &'a str,
    pub(super) backend: &'a str,
    pub(super) tokens: chatgpt::Tokens,
    pub(super) raw_listing: &'a [u8],
}

impl ConnectionSetup {
    pub(super) fn install_oauth(
        &self,
        OauthInstallRequest {
            before,
            target,
            label,
            issuer,
            backend,
            tokens,
            raw_listing,
        }: OauthInstallRequest<'_>,
    ) -> Result<(), OauthInstallError> {
        let _protection = grapt_login::profile_security::ProtectionBatch::begin()
            .map_err(|_| OauthInstallError::ProtectionUnavailable)?;
        let _mutation = self
            .mutation
            .try_lock()
            .map_err(|_| OauthInstallError::Busy)?;
        let mut store = Store::open(&self.root)?;
        let current = store.load()?;
        if current != before {
            return Err(OauthInstallError::ConnectionsChanged);
        }
        let mut records = current
            .clone()
            .ok_or(OauthInstallError::MetadataNotInitialized)?;
        let id = chatgpt_identity(&records, target)?;
        let existing = records.connections.iter().find(|record| record.id == id);
        if existing.is_some_and(|record| {
            record.family != Family::ChatgptCodex
                || record.catalog_provider.as_str() != "openai"
                || record.method != AuthMethod::OauthDevice
        }) {
            return Err(OauthInstallError::IdentityInUse);
        }
        let now = grapt_store::SystemClock.now();
        let (listing, model) =
            crate::connection_setup::chatgpt_discovery::listing(raw_listing, now.as_millis())?;
        let ids =
            grapt_store::OsRandomIds::seed().map_err(|_| OauthInstallError::IdentityUnavailable)?;
        let (credential_file, discovery_file) = next_key_files(&id, existing, ids.mint().as_str())?;
        let oauth_file = format!(
            "{}.oauth.json",
            credential_file.trim_end_matches(".credential")
        );
        let binding = DestinationBinding::oauth(
            ApiDestination::parse(backend)?,
            OAuthRefreshDestination::parse(issuer)?,
        );
        let connection = Connection {
            id: id.clone(),
            catalog_provider: ProviderId::new("openai")
                .ok_or(OauthInstallError::InvalidProviderIdentity)?,
            family: Family::ChatgptCodex,
            method: AuthMethod::OauthDevice,
            label,
            endpoint: Some(backend.into()),
            watsonx_project: None,
            account: AccountId::new(tokens.account.clone())
                .ok_or(OauthInstallError::InvalidAccountIdentity)?,
            route: ModelRouteId::new("responses").ok_or(OauthInstallError::InvalidRoute)?,
            credential_version: CredentialVersion::new(format!("oauth-{}", ids.mint().as_str()))
                .ok_or(OauthInstallError::InvalidCredentialVersion)?,
            policy_version: PolicyVersion::new("connection-setup-v1")
                .ok_or(OauthInstallError::InvalidConnectionPolicy)?,
            credential_file,
            discovery_file,
            oauth_file: Some(oauth_file),
            credential_format: CredentialFormat::VaultedOAuth {
                binding: binding.clone(),
            },
        };
        if let Some(existing) = records
            .connections
            .iter_mut()
            .find(|record| record.id == id)
        {
            *existing = connection;
        } else {
            records.connections.push(connection);
        }
        select_default_model(&mut records, &id, &listing, model)?;
        let approval = grapt_platform::profile_configuration::ConnectionChange::prepare(
            &self.root,
            current.as_ref(),
            &records,
        )?;
        let (prepared, commit) = store.install_oauth_with(
            &records,
            &id,
            VaultSecret::oauth(tokens)?,
            &binding,
            issuer,
            &listing,
            now,
            || self.prepare_generation(&records),
        )?;
        self.publish_generation(prepared, approval, commit)?;
        Ok(())
    }
}
