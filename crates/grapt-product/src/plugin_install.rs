use std::path::{Path, PathBuf};

use grapt_extensions::{CatalogEnvironment, CatalogSources};
use grapt_plugin::claude::PluginId;

use grapt_extensions::claude_plugin::{
    acquisition, components, data_path, destination, missing_tree, read_market, registry, snapshot,
    snapshot::Snapshot, snapshot::SnapshotError, CatalogError, ComponentError, Installation,
    Market, Registry,
};

#[cfg(test)]
pub(crate) mod remote;
#[cfg(not(test))]
mod remote;
use grapt_api::wire::{
    ApplicationFuture, ClaudePluginRequestDto, ClaudePluginResponseDto, InvalidRequestErrorDto,
    ProjectCurrentLocationQueryDto,
};

pub(crate) struct Installer {
    root: PathBuf,
}
impl Installer {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }
}
impl grapt_api::wire::ClaudePluginApplicationPort for Installer {
    fn install(
        &self,
        _principal: grapt_api::SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
        request: ClaudePluginRequestDto,
    ) -> ApplicationFuture<ClaudePluginResponseDto, InvalidRequestErrorDto> {
        let root = self.root.clone();
        Box::pin(async move {
            let location = crate::locations::resolve_default(&root.to_string_lossy(), &query)
                .await
                .map_err(crate::wire_dto::invalid)?;
            let environment = CatalogEnvironment::read(&root).map_err(crate::wire_dto::invalid)?;
            let directory = location.directory;
            let (environment, directory, request, plan) = tokio::task::spawn_blocking(move || {
                let plan = remote::preflight(environment.clone(), &directory, &request)?;
                Ok::<_, InstallError>((environment, directory, request, plan))
            })
            .await
            .map_err(InstallError::PreflightTask)
            .map_err(crate::wire_dto::invalid)?
            .map_err(crate::wire_dto::invalid)?;
            let prepared = match plan {
                Some(plan) => Some(plan.acquire().await.map_err(crate::wire_dto::invalid)?),
                None => None,
            };
            tokio::task::spawn_blocking(move || {
                publish_with(environment, &directory, request, prepared)
            })
            .await
            .map_err(InstallError::InstallTask)
            .map_err(crate::wire_dto::invalid)?
            .map_err(crate::wire_dto::invalid)
        })
    }
}

#[cfg(test)]
pub(crate) fn perform_with(
    environment: CatalogEnvironment,
    directory: &str,
    request: ClaudePluginRequestDto,
) -> Result<ClaudePluginResponseDto, InstallError> {
    publish_with(environment, directory, request, None)
}
/// Register a marketplace read from a local directory, refusing one that
/// would replace a different marketplace of the same name.
fn add_local_market(
    registry: &mut Registry,
    directory: &str,
    source: &str,
) -> Result<String, InstallError> {
    let source = remote::local_source(directory, source)?
        .ok_or(InstallError::MarketplaceNeedsAcquisition)?;
    let metadata = std::fs::symlink_metadata(&source).map_err(SnapshotError::Io)?;
    snapshot::unlinked(&metadata)?;
    if !metadata.is_dir() {
        return Err(InstallError::MarketplaceDirectory);
    }
    let root = std::fs::canonicalize(source).map_err(SnapshotError::Io)?;
    let (market, digest) = read_market(&root)?;
    match registry.marketplaces.get(&market.name) {
        Some(previous)
            if previous.root != root || previous.digest != digest || previous.remote.is_some() =>
        {
            return Err(InstallError::MarketplaceReplacement);
        }
        _ => {}
    }
    let message = format!(
        "Marketplace {} added ({} plugins, {} invalid entries)",
        market.name.as_str(),
        market.entries.len(),
        market.refused.len()
    );
    registry.marketplaces.insert(
        market.name,
        Market {
            root,
            digest,
            remote: None,
        },
    );
    Ok(message)
}

/// An install activates the plugin: the catalogs it changes must still read
/// with the proposed configuration in place of the user's current one.
fn validate_activation(
    directory: &str,
    environment: &CatalogEnvironment,
    config_path: &Path,
    output: &str,
) -> Result<(), InstallError> {
    let mut sources = CatalogSources::read(Path::new(directory), environment.clone())
        .map_err(InstallError::Activation)?;
    let value = grapt_config::decode(
        output.as_bytes(),
        grapt_extensions::bounds().map_err(InstallError::ConfigBounds)?,
    )
    .map_err(InstallError::ProposedConfig)?
    .into_value();
    if let Some(document) = sources.documents.iter_mut().find(|document| {
        std::fs::canonicalize(&document.source).ok().as_deref() == Some(config_path)
    }) {
        document.value = value;
    } else {
        sources.documents.push(grapt_extensions::CatalogDocument {
            directory: environment.config.clone(),
            source: config_path.to_string_lossy().into_owned(),
            origin: grapt_plugin::PluginOrigin::UserGlobal,
            value,
        });
    }
    crate::catalogs::validate_prompt_catalog(&sources)?;
    crate::agent_definitions::Catalog::from_sources_typed(&sources)?;
    crate::hooks::settings_from_catalog(&sources)?;
    Ok(())
}

pub(crate) fn publish_with(
    environment: CatalogEnvironment,
    directory: &str,
    request: ClaudePluginRequestDto,
    prepared: Option<remote::Prepared>,
) -> Result<ClaudePluginResponseDto, InstallError> {
    crate::hook_import::check_origin(&environment, directory).map_err(InstallError::Origin)?;
    let activating = matches!(&request, ClaudePluginRequestDto::Install { .. });
    grapt_extensions::user_config::file::publish_typed(
        environment,
        move |before, config_path, environment| {
            let document = grapt_config::decode(
                before,
                grapt_extensions::bounds().map_err(InstallError::ConfigBounds)?,
            )
            .map_err(InstallError::ConfigDecode)?;
            let mut registry = registry(
                document
                    .value()
                    .get("claudePlugins")
                    .map(|v| grapt_extensions::config_json(v.value()))
                    .transpose()
                    .map_err(InstallError::ConfigValue)?
                    .as_ref(),
            )?;
            let message = match request {
                ClaudePluginRequestDto::MarketplaceAdd { source } => {
                    if let Some(prepared) = prepared {
                        remote::add_market(&mut registry, &environment.config, prepared)?
                    } else {
                        add_local_market(&mut registry, directory, source.as_str())?
                    }
                }
                ClaudePluginRequestDto::Install { plugin } => install(
                    &mut registry,
                    plugin.as_str(),
                    &environment.config,
                    prepared,
                )?,
            };
            if registry.marketplaces.len() > 64 || registry.installed.len() > 64 {
                return Err(InstallError::RegistryLimit);
            }
            let encoded = serde_json::to_string(&registry).map_err(InstallError::ConfigEncode)?;
            let mut output =
                String::from_utf8(before.to_vec()).map_err(InstallError::ConfigEncoding)?;
            grapt_extensions::user_config::edit::change(
                &mut output,
                &document,
                &["claudePlugins"],
                Some(&encoded),
            )
            .map_err(InstallError::ConfigEdit)?;
            if output.len() > grapt_extensions::DOCUMENT_BYTES {
                return Err(InstallError::ConfigSize);
            }
            grapt_config::decode(
                output.as_bytes(),
                grapt_extensions::bounds().map_err(InstallError::ConfigBounds)?,
            )
            .map_err(InstallError::UpdatedConfig)?;
            if activating {
                validate_activation(directory, &environment, config_path, &output)?;
            }
            let result = ClaudePluginResponseDto {
                message: grapt_api::wire::BoundedString::try_new(message)
                    .map_err(|_| InstallError::ResponseSize)?,
            };
            Ok((output.into_bytes(), result))
        },
    )
    .map_err(InstallError::Publication)?
}
fn install(
    registry: &mut Registry,
    id: &str,
    config: &Path,
    prepared: Option<remote::Prepared>,
) -> Result<String, InstallError> {
    let identity = PluginId::new(id)?;
    let name = identity.name();
    let market_name = identity.marketplace();
    let repaired = match recorded(registry, &identity)? {
        Recorded::Absent => false,
        Recorded::Intact => return Ok(format!("Plugin {id} is already installed")),
        Recorded::Missing => true,
    };
    if registry.installed.len() >= 64 {
        return Err(InstallError::InstallLimit);
    }
    let source = registry
        .marketplaces
        .get(market_name)
        .ok_or(InstallError::MarketplaceMissing)?;
    let (market, digest) = read_market(&source.root)?;
    if digest != source.digest || &market.name != market_name {
        return Err(InstallError::MarketplaceChanged);
    }
    let snapshot = match prepared {
        Some(prepared) => {
            let remote::Kind::Plugin(expected) = prepared.kind else {
                return Err(InstallError::UnexpectedPreparedSource);
            };
            if &expected != source {
                return Err(InstallError::ProvenanceChanged);
            }
            prepared.acquired.snapshot
        }
        None => {
            if source.remote.is_some() {
                return Err(InstallError::PluginNeedsAcquisition);
            }
            let relative = market.local_source(name)?;
            let root = source.root.join(relative);
            if !std::fs::canonicalize(&root)
                .map_err(SnapshotError::Io)?
                .starts_with(&source.root)
            {
                return Err(InstallError::PluginOutsideMarketplace);
            }
            Snapshot::capture(&root)?
        }
    };
    let total = registry
        .installed
        .values()
        .try_fold(snapshot.bytes, |sum, entry| sum.checked_add(entry.bytes))
        .ok_or(InstallError::AssetOverflow)?;
    if total > 128 * 1024 * 1024 {
        return Err(InstallError::AssetBound);
    }
    let entry = market
        .entries
        .get(name)
        .ok_or(InstallError::MissingEntry)?
        .clone();
    let manifest = components::validate(&snapshot, &entry)?;
    if registry
        .installed
        .values()
        .any(|entry| entry.namespace == manifest.name)
    {
        return Err(InstallError::DuplicateNamespace);
    }
    let root = snapshot.publish(config)?;
    let data = data_path(config, id);
    destination::Parent::open(&data.join(".probe"), true).map_err(SnapshotError::Io)?;
    #[cfg(unix)]
    for directory in [data.clone(), config.join("claude-plugins/data")] {
        std::fs::File::open(directory)
            .and_then(|file| file.sync_all())
            .map_err(SnapshotError::Io)?;
    }
    registry.installed.insert(
        identity,
        Installation {
            root,
            digest: snapshot.digest,
            namespace: manifest.name,
            bytes: snapshot.bytes,
            entry,
        },
    );
    Ok(if repaired {
        format!("Plugin {id} reinstalled; its missing installed tree was replaced")
    } else {
        format!("Plugin {id} installed")
    })
}

/// What an install request finds already recorded under its identity.
enum Recorded {
    Absent,
    Intact,
    /// The recorded tree is gone and its record was dropped, so the request
    /// installs again in its place rather than refusing on a snapshot that
    /// can never be read.
    Missing,
}

fn recorded(registry: &mut Registry, identity: &PluginId) -> Result<Recorded, InstallError> {
    let Some(previous) = registry.installed.get(identity) else {
        return Ok(Recorded::Absent);
    };
    match Snapshot::capture(&previous.root) {
        Ok(snapshot) if snapshot.digest != previous.digest => Err(InstallError::TreeChanged),
        Ok(_) => Ok(Recorded::Intact),
        Err(error) if missing_tree(&previous.root, &error) => {
            registry.installed.remove(identity);
            Ok(Recorded::Missing)
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn decode_registry(before: &[u8]) -> Result<Registry, InstallError> {
    let document = grapt_config::decode(
        before,
        grapt_extensions::bounds().map_err(InstallError::ConfigBounds)?,
    )
    .map_err(InstallError::ConfigDecode)?;
    Ok(registry(
        document
            .value()
            .get("claudePlugins")
            .map(|value| grapt_extensions::config_json(value.value()))
            .transpose()
            .map_err(InstallError::ConfigValue)?
            .as_ref(),
    )?)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum InstallError {
    #[error("plugin preflight could not finish")]
    PreflightTask(#[source] tokio::task::JoinError),
    #[error("plugin installer could not finish")]
    InstallTask(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Catalog(#[from] CatalogError),
    #[error("{0}")]
    Component(#[from] ComponentError),
    #[error("{0}")]
    Snapshot(#[from] SnapshotError),
    #[error("{0}")]
    Acquisition(#[from] acquisition::AcquisitionError),
    #[error("{0}")]
    Claude(#[from] grapt_plugin::ClaudeError),
    #[error("proposed plugin configuration is invalid")]
    ProposedConfig(#[source] grapt_config::JsoncError),
    #[error("user plugin config is malformed")]
    ConfigDecode(#[source] grapt_config::JsoncError),
    #[error("plugin registry cannot be encoded")]
    ConfigEncode(#[source] serde_json::Error),
    #[error("user plugin config is not UTF-8")]
    ConfigEncoding(#[source] std::string::FromUtf8Error),
    #[error("updated plugin configuration is invalid")]
    UpdatedConfig(#[source] grapt_config::JsoncError),
    #[error("{0}")]
    Origin(#[source] crate::hook_import::HookOriginError),
    #[error("{0}")]
    Publication(#[source] grapt_extensions::user_config::file::PublishError),
    #[error("{0}")]
    ConfigBounds(grapt_extensions::CatalogError),
    #[error("{0}")]
    ConfigValue(grapt_extensions::CatalogError),
    #[error("{0}")]
    ConfigEdit(grapt_extensions::user_config::edit::EditError),
    #[error("{0}")]
    Activation(grapt_extensions::CatalogError),
    #[error("remote marketplace requires acquisition before publication")]
    MarketplaceNeedsAcquisition,
    #[error("local marketplace source must be a directory")]
    MarketplaceDirectory,
    #[error(
        "marketplace already exists with different contents; Grapt does not support replacing it"
    )]
    MarketplaceReplacement,
    #[error("Claude plugin registry exceeds 64 entries")]
    RegistryLimit,
    #[error("plugin registry exceeds user configuration bound")]
    ConfigSize,
    #[error("plugin response exceeds its bound")]
    ResponseSize,
    #[error("installed plugin tree changed; activation refused")]
    TreeChanged,
    #[error("Claude plugin registry exceeds 64 installs")]
    InstallLimit,
    #[error("marketplace is not added; run plugin marketplace add first")]
    MarketplaceMissing,
    #[error("marketplace catalog changed; Grapt does not support marketplace updates")]
    MarketplaceChanged,
    #[error("prepared marketplace source does not match plugin operation")]
    UnexpectedPreparedSource,
    #[error("marketplace provenance changed during acquisition; retry")]
    ProvenanceChanged,
    #[error("remote plugin requires acquisition before publication")]
    PluginNeedsAcquisition,
    #[error("plugin source escapes its marketplace")]
    PluginOutsideMarketplace,
    #[error("installed plugin byte count overflowed")]
    AssetOverflow,
    #[error("installed plugin assets exceed 128 MiB")]
    AssetBound,
    #[error("plugin entry disappeared")]
    MissingEntry,
    #[error("another installed plugin has this namespace")]
    DuplicateNamespace,
    #[error("marketplace changed; retry after an explicit update")]
    PreflightChanged,
    #[error("prepared plugin source does not match marketplace operation")]
    UnexpectedPreparedPlugin,
    #[error("remote marketplace has no catalog")]
    MissingMarketplaceCatalog,
    #[error(
        "marketplace already exists with different contents; use an explicit update when available"
    )]
    RemoteMarketplaceReplacement,
    #[error("retained marketplace catalog changed; activation refused")]
    RetainedMarketplaceChanged,
    #[error("Claude plugin registry exceeds 64 marketplaces")]
    MarketplaceLimit,
}
