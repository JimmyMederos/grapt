//! Installed Claude packages compose into the existing catalogs, never the JS supervisor.
mod acquisition;
mod acquisition_guard;
pub(crate) mod components;
mod destination;
mod git_command;
mod git_tree;
pub(crate) mod hooks;
mod operation;
mod remote;
pub(crate) mod snapshot;
#[cfg(test)]
mod tests;

use crate::catalog_config::{CatalogEnvironment, CatalogSources};
use grapt_plugin::claude::{Manifest, Marketplace, Name, PluginId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use snapshot::{Snapshot, SnapshotError};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) use components::{activate_skill, commands, skills};
pub(crate) use operation::Installer;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    #[serde(default)]
    marketplaces: BTreeMap<Name, Market>,
    #[serde(default)]
    installed: BTreeMap<PluginId, Installation>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Market {
    root: PathBuf,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote: Option<RemoteMarket>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoteMarket {
    source: grapt_plugin::claude::GitSource,
    commit: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Installation {
    pub(crate) root: PathBuf,
    digest: String,
    namespace: Name,
    bytes: usize,
    entry: Value,
}
pub(crate) struct Loaded {
    pub(crate) installation: Installation,
    pub(crate) snapshot: Snapshot,
    pub(crate) manifest: Manifest,
    data: PathBuf,
}
fn registry(value: Option<&Value>) -> Result<Registry, CatalogError> {
    let registry: Registry = match value {
        Some(value) => {
            serde_json::from_value(value.clone()).map_err(CatalogError::RegistryDecode)?
        }
        None => Registry::default(),
    };
    if registry.marketplaces.len() > 64 || registry.installed.len() > 64 {
        return Err(CatalogError::RegistryLimit);
    }
    if registry
        .installed
        .values()
        .try_fold(0usize, |sum, entry| sum.checked_add(entry.bytes))
        .is_none_or(|bytes| bytes > 128 * 1024 * 1024)
    {
        return Err(CatalogError::AssetBound);
    }
    Ok(registry)
}
fn data_path(config: &Path, selector: &str) -> PathBuf {
    // A full selector hash avoids the upstream sanitization alias between IDs.
    let digest =
        grapt_plugin::claude::tree_digest(std::iter::once((selector, b"".as_slice(), false)));
    config.join("claude-plugins/data").join(digest)
}
pub(crate) fn loaded(sources: &CatalogSources) -> Result<Vec<Loaded>, CatalogError> {
    let mut records = BTreeMap::new();
    for document in &sources.documents {
        let Some(value) = document.value.get("claudePlugins") else {
            continue;
        };
        if !crate::catalog_config::user_owned(document.origin) {
            return Err(CatalogError::InstallOrigin(document.refusal(
                "Claude plugin installs require user-owned configuration",
            )));
        }
        for (key, record) in registry(Some(
            &crate::catalog_config::config_json(value.value())
                .map_err(CatalogError::Configuration)?,
        ))?
        .installed
        {
            if records.insert(key, record).is_some() {
                return Err(CatalogError::DuplicateInstall);
            }
        }
    }
    let config = &sources.environment.config;
    let cache = config.join("claude-plugins/cache");
    if records.len() > 64
        || records
            .values()
            .try_fold(0usize, |sum, entry| sum.checked_add(entry.bytes))
            .is_none_or(|bytes| bytes > 128 * 1024 * 1024)
    {
        return Err(CatalogError::EffectiveAssetBound);
    }
    let mut result = Vec::new();
    for (id, installation) in records {
        if installation.root.parent() != Some(cache.as_path()) {
            return Err(CatalogError::OutsideCache);
        }
        let snapshot = Snapshot::capture(&installation.root)?;
        if snapshot.digest != installation.digest || snapshot.bytes != installation.bytes {
            return Err(CatalogError::TreeChanged);
        }
        let manifest = components::validate(&snapshot, &installation.entry)?;
        if manifest.name != installation.namespace {
            return Err(CatalogError::NamespaceChanged);
        }
        let data = data_path(config, &id.to_string());
        result.push(Loaded {
            installation,
            snapshot,
            manifest,
            data,
        });
    }
    if result.len() > 64 {
        return Err(CatalogError::EffectiveInstallBound);
    }
    Ok(result)
}
fn read_market(root: &Path) -> Result<(Marketplace, String), CatalogError> {
    let relative = Path::new(".claude-plugin/marketplace.json");
    let opened = crate::source_file::open_contained(root, relative).map_err(SnapshotError::Io)?;
    let metadata = opened.file.metadata().map_err(SnapshotError::Io)?;
    snapshot::unlinked(&metadata)?;
    if !metadata.is_file() || !opened.inside(root).map_err(SnapshotError::Io)? {
        return Err(CatalogError::MarketplaceFile);
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    (&opened.file)
        .take(grapt_plugin::claude::DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(SnapshotError::Io)?;
    parse_market(&bytes)
}
fn parse_market(bytes: &[u8]) -> Result<(Marketplace, String), CatalogError> {
    let marketplace = Marketplace::parse(bytes)?;
    let digest =
        grapt_plugin::claude::tree_digest(std::iter::once(("marketplace.json", bytes, false)));
    Ok((marketplace, digest))
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CatalogError {
    #[error("{0}")]
    Projection(String),
    #[error("{0}")]
    ProjectionJson(#[from] serde_json::Error),
    #[error("{0}")]
    Snapshot(#[from] snapshot::SnapshotError),
    #[error("{0}")]
    Component(#[from] components::ComponentError),
    #[error("{0}")]
    Claude(#[from] grapt_plugin::ClaudeError),
    #[error("Claude plugin registry is malformed")]
    RegistryDecode(#[source] serde_json::Error),
    #[error("plugin hook configuration cannot be encoded")]
    HookEncode(#[source] serde_json::Error),
    #[error("plugin hook configuration exceeds the catalog bounds")]
    HookBounds(#[source] grapt_config::JsoncError),
    #[error("{0}")]
    Configuration(crate::catalog_config::CatalogError),
    #[error("{0}")]
    InstallOrigin(String),
    #[error("{0}")]
    Project(String),
    #[error("{0}")]
    Bounds(crate::catalog_config::CatalogError),
    #[error("{0}")]
    Markdown(#[from] crate::catalog_markdown::MarkdownError),
    #[error("{0}")]
    PromptExpansion(#[source] grapt_plugin::claude::prompt::ExpansionError),
    #[error("plugin command name or description exceeds the command catalog contract")]
    CommandContract,
    #[error("plugin skill requires manual invocation through its slash command")]
    ManualInvocation,
    #[error("plugin root absent")]
    RootAbsent,
    #[error("plugin data path absent")]
    DataAbsent,
    #[error("plugin project path absent")]
    ProjectAbsent,
    #[error("Claude plugin registry exceeds 64 marketplaces or installs")]
    RegistryLimit,
    #[error("installed plugin assets exceed 128 MiB")]
    AssetBound,
    #[error("duplicate Claude plugin installation in configuration sources")]
    DuplicateInstall,
    #[error("effective installed plugin catalog exceeds its count or 128 MiB bound")]
    EffectiveAssetBound,
    #[error("installed plugin root is outside its user cache")]
    OutsideCache,
    #[error("installed plugin tree changed; activation refused")]
    TreeChanged,
    #[error("installed plugin namespace changed")]
    NamespaceChanged,
    #[error("effective Claude plugin catalog exceeds 64 installations")]
    EffectiveInstallBound,
    #[error("marketplace catalog must be a contained regular file")]
    MarketplaceFile,
}

/// A catalog source refusal, as the plugin catalog reports it.
impl From<crate::catalog_config::CatalogError> for CatalogError {
    fn from(error: crate::catalog_config::CatalogError) -> Self {
        Self::Configuration(error)
    }
}

impl From<String> for CatalogError {
    fn from(diagnostic: String) -> Self {
        Self::Projection(diagnostic)
    }
}
