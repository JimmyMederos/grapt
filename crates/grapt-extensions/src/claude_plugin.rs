//! Installed Claude packages compose into the existing catalogs, never the JS supervisor.
pub mod acquisition;
mod acquisition_guard;
pub mod components;
/// Exclusive, no-follow publication adapted from the existing CLI importer.
/// Copyright 2025 OpenAI.
/// Apache-2.0. Modified for the product installer and existing nix dependency.
pub mod destination {
    #[cfg(unix)]
    mod unix;
    #[cfg(unix)]
    pub use unix::Parent;
    #[cfg(windows)]
    mod windows;
    #[cfg(windows)]
    pub use windows::Parent;
}
mod git_tree;
pub mod hooks;
pub mod snapshot;

#[cfg(feature = "testkit")]
pub mod testkit {
    pub use super::acquisition_guard::Guard as AcquisitionGuard;
}

use crate::CatalogSources;
use grapt_plugin::claude::{Manifest, Marketplace, Name, PluginId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use snapshot::{Snapshot, SnapshotError};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    #[serde(default)]
    pub marketplaces: BTreeMap<Name, Market>,
    #[serde(default)]
    pub installed: BTreeMap<PluginId, Installation>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Market {
    pub root: PathBuf,
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteMarket>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteMarket {
    pub source: grapt_plugin::claude::GitSource,
    pub commit: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Installation {
    pub root: PathBuf,
    pub digest: String,
    pub namespace: Name,
    pub bytes: usize,
    pub entry: Value,
}
#[derive(Debug)]
pub struct Loaded {
    pub installation: Installation,
    pub snapshot: Snapshot,
    pub manifest: Manifest,
    data: PathBuf,
}
pub fn registry(value: Option<&Value>) -> Result<Registry, CatalogError> {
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
pub fn data_path(config: &Path, selector: &str) -> PathBuf {
    // A full selector hash avoids the upstream sanitization alias between IDs.
    let digest =
        grapt_plugin::claude::tree_digest(std::iter::once((selector, b"".as_slice(), false)));
    config.join("claude-plugins/data").join(digest)
}
pub fn loaded(sources: &CatalogSources) -> Result<Vec<Loaded>, CatalogError> {
    let mut records = BTreeMap::new();
    for document in &sources.documents {
        let Some(value) = document.value.get("claudePlugins") else {
            continue;
        };
        if !crate::user_owned(document.origin) {
            return Err(CatalogError::InstallOrigin(document.refusal(
                "Claude plugin installs require user-owned configuration",
            )));
        }
        for (key, record) in registry(Some(
            &crate::config_json(value.value()).map_err(CatalogError::Configuration)?,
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
        let snapshot = match Snapshot::capture(&installation.root) {
            Ok(snapshot) => snapshot,
            // A cache tree removed from disk makes only its own plugin
            // unavailable: the rest of the catalog still loads, and a reinstall
            // repairs it. A tree that is present but changed still refuses.
            Err(error) if missing_tree(&installation.root, &error) => {
                crate::server_log::warn(format_args!(
                    "Claude plugin {id} is unavailable because its installed tree {} is missing; reinstall it to repair",
                    installation.root.display()
                ));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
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
/// Whether `error` came from capturing a recorded install whose whole tree is
/// absent, as opposed to one that is present and unreadable or changed.
pub fn missing_tree(root: &Path, error: &SnapshotError) -> bool {
    matches!(error, SnapshotError::Io(source) if source.kind() == std::io::ErrorKind::NotFound)
        && matches!(
            std::fs::symlink_metadata(root),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound
        )
}
pub fn read_market(root: &Path) -> Result<(Marketplace, String), CatalogError> {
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
pub fn parse_market(bytes: &[u8]) -> Result<(Marketplace, String), CatalogError> {
    let marketplace = Marketplace::parse(bytes)?;
    let digest =
        grapt_plugin::claude::tree_digest(std::iter::once(("marketplace.json", bytes, false)));
    Ok((marketplace, digest))
}

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("{0}")]
    Projection(String),
    #[error("{0}")]
    ProjectionJson(#[from] serde_json::Error),
    #[error("{0}")]
    Snapshot(#[from] snapshot::SnapshotError),
    #[error("{0}")]
    Component(#[from] ComponentError),
    #[error("{0}")]
    Claude(#[from] grapt_plugin::ClaudeError),
    #[error("{0}")]
    AgentSpec(#[from] crate::agent_spec::AgentSpecError),
    #[error("Claude plugin registry is malformed")]
    RegistryDecode(#[source] serde_json::Error),
    #[error("plugin hook configuration cannot be encoded")]
    HookEncode(#[source] serde_json::Error),
    #[error("plugin hook configuration exceeds the catalog bounds")]
    HookBounds(#[source] grapt_config::JsoncError),
    #[error("{0}")]
    Configuration(crate::CatalogError),
    #[error("{0}")]
    InstallOrigin(String),
    #[error("{0}")]
    Project(String),
    #[error("{0}")]
    Bounds(crate::CatalogError),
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

/// Why one component of an installed package is refused.
#[derive(Debug, thiserror::Error)]
pub enum ComponentError {
    #[error("{0}")]
    Claude(#[from] grapt_plugin::ClaudeError),
    #[error("plugin Markdown is not UTF-8")]
    MarkdownEncoding(#[source] std::str::Utf8Error),
    #[error("plugin agent Markdown is not UTF-8")]
    AgentEncoding(#[source] std::str::Utf8Error),
    #[error("{0}")]
    Markdown(#[from] crate::catalog_markdown::ParseError),
    #[error("{0}")]
    Agent(#[from] crate::agent_spec::AgentSpecError),
    #[error("Claude plugin component {} is not supported by Grapt", .0.escape_debug())]
    UnsupportedComponent(String),
    #[error("Claude plugin frontmatter {} is not supported yet", .0.escape_debug())]
    UnsupportedFrontmatter(String),
    #[error("declared plugin component path does not exist")]
    DeclaredPathMissing,
    #[error("plugin Markdown source is missing")]
    MarkdownMissing,
    #[error("plugin Markdown exceeds 256 KiB")]
    MarkdownSize,
    #[error("plugin prompt exceeds 64 KiB")]
    PromptSize,
    #[error("plugin frontmatter must be an object")]
    FrontmatterObject,
    #[error("plugin frontmatter key must be a string")]
    FrontmatterKey,
    #[error("plugin frontmatter text has the wrong type")]
    FrontmatterText,
    #[error("plugin invocation flag must be boolean")]
    InvocationFlag,
    #[error("plugin prompt metadata exceeds 8192 bytes")]
    MetadataSize,
    #[error("skill metadata must be an object")]
    MetadataObject,
    #[error("plugin invocation metadata must be boolean")]
    InvocationMetadata,
    #[error("plugin shell interpolation is not supported yet")]
    ShellInterpolation,
    #[error("plugin body has an unclosed runtime variable")]
    UnclosedVariable,
    #[error("plugin body requires an unsupported runtime variable")]
    UnsupportedVariable,
    #[error("plugin contains duplicate skill names")]
    DuplicateSkill,
    #[error("plugin exceeds 128 skills")]
    SkillLimit,
    #[error("command has no name")]
    CommandNameMissing,
    #[error("command path escaped its root")]
    CommandOutsideRoot,
    #[error("command is not Markdown")]
    CommandNotMarkdown,
    #[error("plugin contains duplicate command names")]
    DuplicateCommand,
    #[error("plugin exceeds 128 commands")]
    CommandLimit,
    #[error("plugin path context is malformed")]
    MalformedPaths,
    #[error("expanded plugin content exceeds 64 KiB")]
    ExpandedSize,
    #[error("plugin exceeds 64 agents")]
    AgentLimit,
    #[error("declared plugin agent is not a file")]
    AgentMissing,
    #[error("plugin agent Markdown exceeds 256 KiB")]
    AgentSize,
    #[error("plugin agent namespace is missing")]
    AgentNamespace,
    #[error("plugin agent scoped name exceeds its bounded identifier contract")]
    AgentNameBound,
    #[error("plugin contains duplicate agent names")]
    DuplicateAgent,
    #[error("declared plugin hooks file is absent")]
    HookFileMissing,
    #[error("plugin hook file must be an object")]
    HookFileObject,
    #[error("plugin hook file contains an unsupported field")]
    HookFileField,
    #[error("plugin hook file requires a hooks wrapper")]
    HookWrapper,
    #[error("plugin hooks must be an event object")]
    HookEventObject,
    #[error("plugin tool hooks require a Claude tool payload adapter in a later slice")]
    ToolHook,
    #[error("plugin lifecycle matchers are not supported yet")]
    LifecycleMatcher,
}

/// A catalog source refusal, as the plugin catalog reports it.
impl From<crate::CatalogError> for CatalogError {
    fn from(error: crate::CatalogError) -> Self {
        Self::Configuration(error)
    }
}

impl From<String> for CatalogError {
    fn from(diagnostic: String) -> Self {
        Self::Projection(diagnostic)
    }
}
