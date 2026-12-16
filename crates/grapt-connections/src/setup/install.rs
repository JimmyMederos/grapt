//! Connection record construction for verified key and ChatGPT OAuth installs.

use crate::catalog::{CatalogError, KeyProvider};
use crate::setup::chatgpt_discovery::{self, ChatGptListingError};
use crate::store::{
    next_key_files, AuthMethod, Connection, Connections, CredentialFormat, DefaultModel, Family,
};
use grapt_login::chatgpt;
use grapt_login::vault::{
    ApiDestination, DestinationBinding, OAuthRefreshDestination, VaultError, VaultSecret,
};
use grapt_types::{
    AccountId, CredentialVersion, IdAuthority, ModelId, ModelRouteId, PolicyVersion, ProviderId,
};

impl std::fmt::Debug for KeySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Vault(_) => f.write_str("KeySource::Vault(<redacted>)"),
            Self::Environment { name, .. } => f
                .debug_struct("KeySource::Environment")
                .field("name", name)
                .finish_non_exhaustive(),
        }
    }
}

pub enum KeySource {
    Vault(grapt_login::key::VerifiedKey),
    Environment {
        name: String,
        verified: grapt_login::key::VerifiedKey,
    },
}

/// Where a verified key's secret comes from. It fixes the connection's
/// method, account and stored credential format.
#[derive(Debug, Clone, Copy)]
pub enum KeyKind {
    AzureCli,
    GoogleAdc,
    AwsChain,
    Key,
}

impl KeyKind {
    pub fn of(secret: &VaultSecret) -> Self {
        match secret.expose() {
            grapt_login::vault::CredentialView::AzureCli => Self::AzureCli,
            grapt_login::vault::CredentialView::VertexAdc => Self::GoogleAdc,
            grapt_login::vault::CredentialView::AwsChain(_) => Self::AwsChain,
            _ => Self::Key,
        }
    }

    pub fn method(self) -> AuthMethod {
        match self {
            Self::AzureCli => AuthMethod::AzureCli,
            Self::GoogleAdc => AuthMethod::GoogleAdc,
            Self::AwsChain => AuthMethod::AwsChain,
            Self::Key => AuthMethod::Key,
        }
    }

    pub fn account(self) -> &'static str {
        match self {
            Self::AzureCli => "azure-cli",
            Self::GoogleAdc => "google-adc",
            Self::AwsChain => "aws-chain",
            Self::Key => "api-key",
        }
    }

    /// The stored format: ambient credentials first, then an environment
    /// key, a Cloudflare gateway, a Messages bearer, else a vaulted key.
    pub fn format(
        self,
        binding: &DestinationBinding,
        environment: bool,
        cloudflare: Option<grapt_types::cloudflare::CloudflareGatewayScope>,
        messages_destination: Option<grapt_login::vault::MessagesDestination>,
    ) -> CredentialFormat {
        match self {
            Self::AzureCli => CredentialFormat::AzureCli {
                binding: binding.clone(),
            },
            Self::GoogleAdc => CredentialFormat::GoogleAdc {
                binding: binding.clone(),
            },
            Self::AwsChain => CredentialFormat::AwsChain {
                binding: binding.clone(),
            },
            Self::Key if environment => CredentialFormat::LegacyFile,
            Self::Key => {
                if let Some(scope) = cloudflare {
                    CredentialFormat::CloudflareGateway {
                        binding: binding.clone(),
                        scope,
                    }
                } else if let Some(destination) = messages_destination {
                    CredentialFormat::MessagesBearer {
                        binding: binding.clone(),
                        destination,
                    }
                } else {
                    CredentialFormat::Vault {
                        binding: binding.clone(),
                    }
                }
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum KeyRecordError {
    #[error("invalid Messages endpoint")]
    InvalidMessagesEndpoint,
    #[error("{0}")]
    Catalog(#[from] CatalogError),
    #[error("{0}")]
    Store(#[from] std::io::Error),
    #[error("invalid provider identity")]
    InvalidProviderIdentity,
    #[error("invalid key account")]
    InvalidKeyAccount,
    #[error("invalid key route")]
    InvalidKeyRoute,
    #[error("invalid credential version")]
    InvalidCredentialVersion,
    #[error("invalid connection policy")]
    InvalidConnectionPolicy,
}

/// A bearer key for a Messages provider is bound to its parsed endpoint.
pub fn messages_destination(
    provider: KeyProvider,
    base: &str,
) -> Result<Option<grapt_login::vault::MessagesDestination>, KeyRecordError> {
    (provider.family() == Family::AnthropicMessages
        && provider.placement() == grapt_login::key::KeyPlacement::Bearer)
        .then(|| grapt_login::vault::MessagesDestination::parse(base))
        .transpose()
        .map_err(|_| KeyRecordError::InvalidMessagesEndpoint)
}

#[derive(Debug)]
pub struct KeyConnectionInput<'a> {
    pub connection: &'a ProviderId,
    pub provider: KeyProvider,
    pub base: &'a str,
    pub label: String,
    pub source: KeySource,
}

impl std::fmt::Debug for PreparedKeyInstall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedKeyInstall")
            .field("proposed", &self.proposed.id)
            .field("model", &self.model)
            .field("environment", &self.environment)
            .finish_non_exhaustive()
    }
}

pub struct PreparedKeyInstall {
    pub proposed: Connection,
    pub secret: VaultSecret,
    pub binding: DestinationBinding,
    pub listing: Vec<u8>,
    pub model: String,
    pub environment: bool,
}

/// Build the proposed [`Connection`], normalized listing, and default model
/// from a verified key source before profile publication.
pub fn prepare_key_connection(
    records: &Connections,
    input: KeyConnectionInput<'_>,
    ids: &dyn IdAuthority,
) -> Result<PreparedKeyInstall, KeyRecordError> {
    let KeyConnectionInput {
        connection,
        provider,
        base,
        label,
        source,
    } = input;
    let (verified, environment) = match source {
        KeySource::Vault(verified) => (verified, None),
        KeySource::Environment { name, verified } => (verified, Some(name)),
    };
    let cloudflare = verified.cloudflare().cloned();
    let watsonx_project = verified.watsonx_project().cloned();
    let (secret, binding, listing) = verified.into_parts();
    let kind = KeyKind::of(&secret);
    let messages_destination = messages_destination(provider, base)?;
    let listing = provider.supported_listing(&listing)?;
    let model = provider.default_model(&listing)?;
    let (credential_file, discovery_file) = next_key_files(
        connection,
        records
            .connections
            .iter()
            .find(|record| record.id == *connection),
        ids.mint().as_str(),
    )?;
    let proposed = Connection {
        id: connection.clone(),
        catalog_provider: ProviderId::new(provider.id())
            .ok_or(KeyRecordError::InvalidProviderIdentity)?,
        family: provider.family(),
        method: environment
            .as_ref()
            .map_or(kind.method(), |name| AuthMethod::Env { name: name.clone() }),
        label,
        endpoint: Some(
            messages_destination
                .as_ref()
                .map_or(base, |destination| destination.as_str())
                .into(),
        ),
        watsonx_project,
        account: AccountId::new(kind.account()).ok_or(KeyRecordError::InvalidKeyAccount)?,
        route: ModelRouteId::new(provider.route()).ok_or(KeyRecordError::InvalidKeyRoute)?,
        credential_version: CredentialVersion::new(format!("key-{}", ids.mint().as_str()))
            .ok_or(KeyRecordError::InvalidCredentialVersion)?,
        policy_version: PolicyVersion::new("connection-setup-v1")
            .ok_or(KeyRecordError::InvalidConnectionPolicy)?,
        credential_file,
        discovery_file,
        oauth_file: None,
        credential_format: kind.format(
            &binding,
            environment.is_some(),
            cloudflare,
            messages_destination,
        ),
    };
    Ok(PreparedKeyInstall {
        proposed,
        secret,
        binding,
        listing,
        model,
        environment: environment.is_some(),
    })
}

#[derive(Debug, thiserror::Error)]
pub enum OauthRecordError {
    #[error("multiple ChatGPT connections exist; select one with --id")]
    MultipleConnections,
    #[error("invalid ChatGPT connection identity")]
    InvalidIdentity,
    #[error("ChatGPT connection identity is already used by another integration")]
    IdentityInUse,
    #[error("invalid default model")]
    InvalidDefaultModel,
    #[error("invalid ChatGPT model list")]
    InvalidModelList,
    #[error("invalid replacement model")]
    InvalidReplacementModel,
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
}

/// The connection a ChatGPT sign-in installs: the named target, else the one
/// existing ChatGPT connection, else a new `chatgpt` identity.
pub fn chatgpt_identity(
    records: &Connections,
    target: Option<String>,
) -> Result<ProviderId, OauthRecordError> {
    if let Some(target) = target {
        return ProviderId::new(target).ok_or(OauthRecordError::InvalidIdentity);
    }
    let mut existing = records
        .connections
        .iter()
        .filter(|record| record.family == Family::ChatgptCodex);
    let selected = existing.next().map(|record| record.id.clone());
    if existing.next().is_some() {
        return Err(OauthRecordError::MultipleConnections);
    }
    selected
        .or_else(|| ProviderId::new("chatgpt"))
        .ok_or(OauthRecordError::InvalidIdentity)
}

/// Make `model` the default for a first connection, or replace a default on
/// this connection that the new listing no longer offers.
pub fn select_oauth_default_model(
    records: &mut Connections,
    id: &ProviderId,
    listing: &[u8],
    model: String,
) -> Result<(), OauthRecordError> {
    if records.connections.len() == 1 && records.default_model.is_none() {
        records.default_model = Some(DefaultModel {
            provider: id.clone(),
            model: ModelId::new(&model).ok_or(OauthRecordError::InvalidDefaultModel)?,
            variant: None,
        });
    } else if let Some(selected) = records
        .default_model
        .as_mut()
        .filter(|selected| selected.provider == *id)
    {
        let listing: serde_json::Value =
            serde_json::from_slice(listing).map_err(|_| OauthRecordError::InvalidModelList)?;
        if !listing["models"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["slug"].as_str() == Some(selected.model.as_str()))
        }) {
            selected.model =
                ModelId::new(model).ok_or(OauthRecordError::InvalidReplacementModel)?;
            selected.variant = None;
        }
    }
    Ok(())
}

impl std::fmt::Debug for OauthConnectionInput<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OauthConnectionInput")
            .field("target", &self.target)
            .field("label", &self.label)
            .field("issuer", &self.issuer)
            .field("backend", &self.backend)
            .field("now_ms", &self.now_ms)
            .finish_non_exhaustive()
    }
}

pub struct OauthConnectionInput<'a> {
    pub target: Option<String>,
    pub label: String,
    pub issuer: &'a str,
    pub backend: &'a str,
    pub tokens: chatgpt::Tokens,
    pub raw_listing: &'a [u8],
    pub now_ms: i64,
}

impl std::fmt::Debug for PreparedOauthInstall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedOauthInstall")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

pub struct PreparedOauthInstall {
    pub id: ProviderId,
    pub binding: DestinationBinding,
    pub listing: Vec<u8>,
    pub secret: VaultSecret,
}

/// Update `records` with a ChatGPT OAuth connection and return the binding,
/// normalized listing, and vaulted secret ready for atomic store install.
pub fn apply_oauth_connection(
    records: &mut Connections,
    input: OauthConnectionInput<'_>,
    ids: &dyn IdAuthority,
) -> Result<PreparedOauthInstall, OauthRecordError> {
    let OauthConnectionInput {
        target,
        label,
        issuer,
        backend,
        tokens,
        raw_listing,
        now_ms,
    } = input;
    let id = chatgpt_identity(records, target)?;
    let existing = records.connections.iter().find(|record| record.id == id);
    if existing.is_some_and(|record| {
        record.family != Family::ChatgptCodex
            || record.catalog_provider.as_str() != "openai"
            || record.method != AuthMethod::OauthDevice
    }) {
        return Err(OauthRecordError::IdentityInUse);
    }
    let (listing, model) = chatgpt_discovery::listing(raw_listing, now_ms)?;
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
            .ok_or(OauthRecordError::InvalidProviderIdentity)?,
        family: Family::ChatgptCodex,
        method: AuthMethod::OauthDevice,
        label,
        endpoint: Some(backend.into()),
        watsonx_project: None,
        account: AccountId::new(tokens.account.clone())
            .ok_or(OauthRecordError::InvalidAccountIdentity)?,
        route: ModelRouteId::new("responses").ok_or(OauthRecordError::InvalidRoute)?,
        credential_version: CredentialVersion::new(format!("oauth-{}", ids.mint().as_str()))
            .ok_or(OauthRecordError::InvalidCredentialVersion)?,
        policy_version: PolicyVersion::new("connection-setup-v1")
            .ok_or(OauthRecordError::InvalidConnectionPolicy)?,
        credential_file,
        discovery_file,
        oauth_file: Some(oauth_file),
        credential_format: CredentialFormat::VaultedOAuth {
            binding: binding.clone(),
        },
    };
    crate::setup::replace_or_add(records, connection);
    select_oauth_default_model(records, &id, &listing, model)?;
    let secret = VaultSecret::oauth(tokens)?;
    Ok(PreparedOauthInstall {
        id,
        binding,
        listing,
        secret,
    })
}
