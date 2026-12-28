//! Deriving a platform spec from resolved configuration.
//!
//! Split out of `config.rs` under the workspace god-file ceiling. `config.rs`
//! owns the published types and the authority they carry; this owns turning
//! resolved configuration INTO them, which is where every refusal about a
//! malformed or absent field lives.
//!
//! A private sibling: the glob keeps the split a move rather than an interface
//! change, and nothing here is public beyond the crate.

use super::*;

pub(super) fn config_inputs(
    service_root: &Path,
) -> Result<(grapt_config::DiscoveryPlan, ConfigBounds, SourceBounds), ConfigPublicationError> {
    let document_bytes = MaxDocumentBytes::try_new(64 * 1_024)
        .map_err(|error| ConfigPublicationError::Bounds(error.to_string()))?;
    // The profile's own directory only. Its approved bytes are frozen; a
    // document in any directory above it is unapproved and could otherwise
    // redirect provider endpoints and the credentials sent to them.
    let ancestor_depth = MaxAncestorDepth::try_new(1)
        .map_err(|error| ConfigPublicationError::Bounds(error.to_string()))?;
    let documents = MaxDocuments::try_new(2)
        .map_err(|error| ConfigPublicationError::Bounds(error.to_string()))?;
    let value_depth = MaxValueDepth::try_new(16)
        .map_err(|error| ConfigPublicationError::Bounds(error.to_string()))?;
    let document_nodes = MaxDocumentNodes::try_new(4_096)
        .map_err(|error| ConfigPublicationError::Bounds(error.to_string()))?;
    let path_bytes = MaxPathBytes::try_new(MaxPathBytes::CEILING)
        .map_err(|error| ConfigPublicationError::Bounds(error.to_string()))?;
    let bounds = ConfigBounds::new(
        document_bytes,
        ancestor_depth,
        documents,
        value_depth,
        document_nodes,
    );
    let source_bounds = SourceBounds::from_config_bounds(bounds, path_bytes)
        .map_err(|error| ConfigPublicationError::Bounds(error.to_string()))?;
    let start = ConfigSourcePath::new(service_root, path_bytes)
        .map_err(|error| ConfigPublicationError::Path(error.to_string()))?;
    // A profile made before the rename keeps reading its legacy file name.
    let spelling = crate::profile_configuration::profile_spelling(service_root)
        .map_err(|error| ConfigPublicationError::Path(error.to_string()))?
        .spelling;
    let file_name = ConfigFileName::new(spelling.config_jsonc())
        .ok_or_else(|| ConfigPublicationError::Path("invalid fixed file name".to_owned()))?;
    Ok((
        grapt_config::DiscoveryPlan::new(start, None, file_name),
        bounds,
        source_bounds,
    ))
}

/// A protocol family's spelling in configuration.
pub(super) fn family_spelling(family: ProtocolFamily) -> &'static str {
    match family {
        ProtocolFamily::OpenAiCompatible => "openai-compatible",
        ProtocolFamily::BedrockConverse => "bedrock-converse",
        ProtocolFamily::CohereChat => "cohere-chat",
        ProtocolFamily::OpenAiResponses => "openai-responses",
        ProtocolFamily::AnthropicMessages => "anthropic-messages",
        ProtocolFamily::VertexAnthropic => "vertex-anthropic",
        ProtocolFamily::GoogleGemini => "google-gemini",
        ProtocolFamily::VertexGemini => "vertex-gemini",
        ProtocolFamily::WatsonxChat => "watsonx-chat",
        ProtocolFamily::ChatGptCodex => "chatgpt-codex",
    }
}

/// Every configured account's non-secret grant, primary first. A grant is what
/// a credential load is checked against; composing them here keeps the typed
/// account and credential version bound to the account that declared them.
pub(super) fn grants(spec: &CatalogSpec) -> Result<CredentialGrants, ConfigPublicationError> {
    let record = CredentialRecordId::new(LOCAL_DOGFOOD_CREDENTIAL_RECORD)
        .ok_or(ConfigPublicationError::LocalCredentialRecord)?;
    let grant = |account: &AccountSpec| CredentialGrant {
        record: record.clone(),
        provider: account.provider.clone(),
        protocol_family: account.protocol_family,
        route: account.routing.route.clone(),
        account: account.routing.account.clone(),
        version: account.routing.credential_version.clone(),
        placement: if matches!(
            account.credential_format,
            grapt_connections::store::CredentialFormat::GoogleAdc { .. }
        ) {
            CredentialPlacement::VertexAdc
        } else if matches!(
            account.credential_format,
            grapt_connections::store::CredentialFormat::AwsChain { .. }
        ) {
            CredentialPlacement::AwsSigV4
        } else if matches!(
            account.credential_format,
            grapt_connections::store::CredentialFormat::AzureCli { .. }
        ) {
            CredentialPlacement::AzureEntra
        } else if account.credential_format.cloudflare().is_some()
            && matches!(
                account.protocol_family,
                ProtocolFamily::OpenAiResponses | ProtocolFamily::AnthropicMessages
            )
        {
            CredentialPlacement::CloudflareGateway
        } else {
            match account.protocol_family {
                ProtocolFamily::AnthropicMessages => {
                    if matches!(
                        account.credential_format,
                        grapt_connections::store::CredentialFormat::MessagesBearer { .. }
                    ) {
                        CredentialPlacement::BearerAuthorization
                    } else {
                        CredentialPlacement::AnthropicApiKey
                    }
                }
                ProtocolFamily::OpenAiResponses
                | ProtocolFamily::ChatGptCodex
                | ProtocolFamily::OpenAiCompatible
                | ProtocolFamily::BedrockConverse
                | ProtocolFamily::CohereChat
                | ProtocolFamily::VertexAnthropic
                | ProtocolFamily::VertexGemini
                | ProtocolFamily::WatsonxChat => CredentialPlacement::BearerAuthorization,
                ProtocolFamily::GoogleGemini => CredentialPlacement::GoogleApiKey,
            }
        },
        storage: if account.credential_environment.is_some() {
            CredentialStorageMode::ProcessEnvironment
        } else if cfg!(windows) && account.credential_format.binding().is_some() {
            CredentialStorageMode::EncryptedFile
        } else {
            CredentialStorageMode::PlaintextFile
        },
        source: account.credential_source.clone(),
        credential_format: account.credential_format.clone(),
        environment: account.credential_environment.clone(),
        chatgpt_files: account.chatgpt_files.clone(),
    };
    Ok(CredentialGrants {
        primary: grant(&spec.primary),
        secondary: spec.secondary.iter().map(grant).collect(),
    })
}

pub(super) fn variants(
    resolution: &Resolution<'_>,
) -> Result<Vec<ModelVariantId>, ConfigPublicationError> {
    let Some(value) = nearest(resolution, &["provider", "variants"]) else {
        return Ok(Vec::new());
    };
    let ConfigValue::Array(values) = value else {
        return Err(ConfigPublicationError::WrongType {
            path: "$.provider.variants",
            expected: "an array of strings",
        });
    };
    let effective_rows = values.len().max(1);
    require_catalog_rows(effective_rows)?;
    let mut seen = BTreeSet::new();
    let mut admitted = Vec::with_capacity(values.len());
    for value in values {
        let Some(raw) = value.value().as_str() else {
            return Err(ConfigPublicationError::WrongType {
                path: "$.provider.variants[]",
                expected: "a string",
            });
        };
        if raw.is_empty() {
            return Err(ConfigPublicationError::Empty {
                path: "$.provider.variants[]",
            });
        }
        if !seen.insert(raw.to_owned()) {
            return Err(ConfigPublicationError::DuplicateVariant(raw.to_owned()));
        }
        admitted.push(id(ModelVariantId::new(raw), "$.provider.variants[]")?);
    }
    Ok(admitted)
}

pub(super) fn install(
    spec: &CatalogSpec,
    generation: Generation,
) -> Result<(ModelRegistry, ResolvedModelTarget), ConfigPublicationError> {
    let catalog = ModelCatalog::load(catalog_version(generation)?, records(spec)?)
        .ok_or(ConfigPublicationError::CatalogRejected)?;
    let registry = ModelRegistry::install(catalog);
    let target = issue(&registry, spec)?;
    Ok((registry, target))
}

impl PublishedConfig {
    /// Every model this effective configuration requires `provider` to offer
    /// for startup to issue its targets: the selected model with any explicit
    /// variant (whether it came from the stored default or a profile
    /// override), fallback targets, and active trusted agent models resolved
    /// by the product's agent catalog for this provider. A replacement
    /// listing that drops any of them must not replace a working one.
    pub fn required_models<'a>(
        &self,
        provider: &ProviderId,
        agent_models: impl Iterator<Item = &'a str>,
    ) -> Vec<(ModelId, Option<ModelVariantId>)> {
        let spec = &self.catalog;
        let selected = (spec.provider() == provider)
            .then(|| (spec.model.clone(), spec.selected_variant.clone()));
        let fallbacks = spec
            .fallback_chain
            .targets()
            .iter()
            .filter(|target| &target.provider == provider)
            .map(|target| (target.model.clone(), None));
        let overrides = agent_models.filter_map(|selection| {
            let (owner, model) = selection.split_once('/')?;
            // Child routing maps older openai references to chatgpt only
            // when the profile has no explicit openai connection.
            let legacy = owner == "openai"
                && provider.as_str() == "chatgpt"
                && !spec
                    .accounts()
                    .any(|account| account.provider.as_str() == owner);
            if owner != provider.as_str() && !legacy {
                return None;
            }
            Some((ModelId::new(model)?, None))
        });
        selected
            .into_iter()
            .chain(fallbacks)
            .chain(overrides)
            .collect()
    }
}

pub(super) fn records(
    spec: &CatalogSpec,
) -> Result<Vec<ModelCatalogRecord>, ConfigPublicationError> {
    for target in spec.fallback_chain.targets() {
        if spec.account_for(&target.provider).is_none()
            || !spec.inventory.as_ref().is_some_and(|inventory| {
                inventory.available().iter().any(|row| {
                    row.provider() == &target.provider
                        && row.id() == &target.model
                        && row.context().is_some()
                })
            })
        {
            return Err(ConfigPublicationError::Load(Box::new(
                UnavailableFallbackTarget,
            )));
        }
    }
    if let Some(inventory) = &spec.inventory {
        return inventory
            .records()
            .map_err(|error| ConfigPublicationError::Load(Box::new(error)));
    }
    let count = spec.variants.len().max(1);
    require_catalog_rows(count)?;
    let mut rows = Vec::with_capacity(count);
    if spec.variants.is_empty() {
        rows.push(ModelCatalogRecord::new(
            spec.provider().clone(),
            spec.model.clone(),
            spec.base_model.clone(),
            spec.family.clone(),
            None,
        ));
    } else {
        for variant in &spec.variants {
            rows.push(ModelCatalogRecord::new(
                spec.provider().clone(),
                spec.model.clone(),
                spec.base_model.clone(),
                spec.family.clone(),
                Some(variant.clone()),
            ));
        }
    }
    Ok(rows)
}

pub(super) fn context_window_override(
    spec: &CatalogSpec,
    resolution: &Resolution<'_>,
) -> Result<Option<u64>, ConfigPublicationError> {
    if !spec.accounts().any(|account| {
        account.catalog_provider.as_str() == "openai"
            && account.protocol_family == ProtocolFamily::ChatGptCodex
    }) {
        return Ok(None);
    }
    nearest(resolution, &["model_context_window"])
        .map(|value| {
            value
                .as_number()
                .and_then(|number| number.as_u64())
                .filter(|value| *value > 0)
                .ok_or(ConfigPublicationError::WrongType {
                    path: "$.model_context_window",
                    expected: "a positive integer",
                })
        })
        .transpose()
}

pub(super) fn require_catalog_rows(actual: usize) -> Result<(), ConfigPublicationError> {
    if actual > MAX_CATALOG_ROWS {
        return Err(ConfigPublicationError::CatalogRows {
            actual,
            bound: MAX_CATALOG_ROWS,
        });
    }
    Ok(())
}

pub(super) fn issue(
    registry: &ModelRegistry,
    spec: &CatalogSpec,
) -> Result<ResolvedModelTarget, ConfigPublicationError> {
    let default = spec
        .selected_variant
        .is_none()
        .then(|| spec.default_variant(spec.provider(), &spec.model))
        .flatten();
    registry
        .issue(
            spec.provider(),
            &spec.model,
            spec.selected_variant.as_ref().or(default.as_ref()),
            spec.routing().clone(),
        )
        .map_err(ConfigPublicationError::Issuance)
}

pub(super) fn catalog_version(
    generation: Generation,
) -> Result<ModelCatalogVersion, ConfigPublicationError> {
    id(
        ModelCatalogVersion::new(format!("platform-config-{}", generation.value())),
        "catalog version",
    )
}

pub(super) fn nearest<'a>(
    resolution: &'a Resolution<'a>,
    path: &[&str],
) -> Option<&'a ConfigValue> {
    resolution
        .contributions_at(path)
        .last()
        .map(|contribution| contribution.value())
}

/// The platform's profile reader also serves repository-approved snapshots.
/// Only the catalog can classify files as user-owned for a given workspace.
pub(super) fn request_overrides(
) -> Result<grapt_config::request_policy::RequestOverrides, ConfigPublicationError> {
    grapt_config::request_policy::RequestOverrides::from_environment(
        std::env::var_os(grapt_types::tool_lens::TOOL_LENS_ENV).as_deref(),
        std::env::var_os(grapt_types::request_cache::CONTEXT_COMPILER_ENV).as_deref(),
    )
    .map_err(|error| ConfigPublicationError::Load(Box::new(error)))
}

pub(super) fn service_tier(
    resolution: &Resolution<'_>,
) -> Result<Option<grapt_config::service_tier::ServiceTier>, ConfigPublicationError> {
    use grapt_config::service_tier::{resolve_service_tier, SERVICE_TIER_ENV};
    resolve_service_tier(resolution, std::env::var_os(SERVICE_TIER_ENV).as_deref())
        .map_err(|error| ConfigPublicationError::Load(Box::new(error)))
}

#[derive(Debug, thiserror::Error)]
#[error("fallback target is missing from the configured model inventory or has no context limit")]
struct UnavailableFallbackTarget;

pub(super) fn fallback_chain(
    resolution: &Resolution<'_>,
) -> Result<grapt_config::fallback::FallbackChain, ConfigPublicationError> {
    grapt_config::fallback::FallbackChain::from_profile(resolution)
        .map_err(|error| ConfigPublicationError::Load(Box::new(error)))
}

pub(super) fn required_string(
    resolution: &Resolution<'_>,
    path: &[&str],
    rendered: &'static str,
) -> Result<String, ConfigPublicationError> {
    optional_string(resolution, path, rendered)?
        .ok_or(ConfigPublicationError::Missing { path: rendered })
}

/// Whether `store.authority` is still named. Configurations written before the
/// store chose its own action keep loading; a value no build ever wrote is
/// still refused, so a damaged configuration is not read as current.
pub(super) fn legacy_store_authority(
    resolution: &Resolution<'_>,
) -> Result<bool, ConfigPublicationError> {
    match optional_string(resolution, &["store", "authority"], "$.store.authority")? {
        None => Ok(false),
        Some(value) if matches!(value.as_str(), "initialize" | "migrate" | "open-ready") => {
            Ok(true)
        }
        Some(other) => Err(ConfigPublicationError::StoreDirective(other)),
    }
}

pub(super) fn optional_string(
    resolution: &Resolution<'_>,
    path: &[&str],
    rendered: &'static str,
) -> Result<Option<String>, ConfigPublicationError> {
    let Some(value) = nearest(resolution, path) else {
        return Ok(None);
    };
    let Some(value) = value.as_str() else {
        return Err(ConfigPublicationError::WrongType {
            path: rendered,
            expected: "a string",
        });
    };
    if value.is_empty() {
        return Err(ConfigPublicationError::Empty { path: rendered });
    }
    Ok(Some(value.to_owned()))
}

pub(super) fn id<T>(value: Option<T>, path: &'static str) -> Result<T, ConfigPublicationError> {
    value.ok_or(ConfigPublicationError::Empty { path })
}
