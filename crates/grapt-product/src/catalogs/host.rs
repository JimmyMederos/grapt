//! Catalog reads through the plugin host: the skill and reference catalogs
//! after plugin transforms, kept inside the host's own containment.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use grapt_api::wire::{ApplicationFuture, InvalidRequestErrorDto, ProjectCurrentLocationQueryDto};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use super::{
    reference_draft, references_from_draft, skill_sources_with_installs, skills_from_sources, Kind,
    SkillCatalog,
};
use crate::application::support::{decode, invalid};
use crate::application::CatalogProjection;
use crate::locations;
use grapt_extensions::CatalogSources;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SkillCatalogError {
    #[error("{0}")]
    Sources(#[from] grapt_extensions::CatalogError),
    #[error("{0}")]
    PluginCatalog(#[from] grapt_extensions::claude_plugin::CatalogError),
    #[error("{0}")]
    Transform(String),
    #[error("plugin skill transform removed the source list")]
    MissingTransformedSources,
    #[error("skill containment path is not UTF-8")]
    NonUtf8ContainmentPath,
    #[error("remote skill source URL is invalid")]
    InvalidRemoteUrl,
    #[error("remote skill source origin exceeds 512 bytes")]
    RemoteOriginTooLong,
    #[error("skill source census exceeds 512 entries")]
    SourceCensusExceeded,
    #[error("skill source type is absent")]
    MissingSourceType,
    #[error("skill source type {0} is unsupported")]
    UnsupportedSourceType(String),
    #[error("skill directory source must be an absolute path")]
    RelativeDirectorySource,
    #[error("skill containment must be an absolute path")]
    RelativeContainmentPath,
    #[error("{0}")]
    Markdown(#[from] grapt_extensions::catalog_markdown::MarkdownError),
    #[error("skill identity is invalid")]
    InvalidSkillIdentity,
    #[error("skill path is not UTF-8")]
    NonUtf8SkillPath,
    #[error("skill {0} is not a string")]
    FieldNotString(&'static str),
    #[error("skill {0} is not a boolean")]
    FieldNotBoolean(&'static str),
    #[error("embedded skill source has no skill")]
    MissingEmbeddedSkill,
    #[error("embedded skill identity is invalid")]
    InvalidEmbeddedSkillIdentity,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CatalogPathError {
    #[error("catalog path exceeds its bound or contains NUL")]
    InvalidPath,
    #[error("expanded catalog path exceeds its bound")]
    ExpandedPathTooLong,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ReferenceCatalogError {
    #[error("resolved reference name is absent")]
    MissingResolvedName,
    #[error("resolved reference source is absent")]
    MissingResolvedSource,
    #[error("reference transform entry must be a name/source pair")]
    InvalidTransformEntry,
    #[error("transformed reference name is invalid")]
    InvalidTransformedName,
    #[error("transformed reference source is invalid")]
    InvalidTransformedSource,
    #[error("transformed reference source type is absent")]
    MissingTransformedSourceType,
    #[error("transformed local reference path must be absolute")]
    RelativeTransformedLocalPath,
    #[error("transformed git reference repository is absent")]
    MissingTransformedGitRepository,
    #[error("transformed reference branch is not a string")]
    TransformedBranchNotString,
    #[error("transformed reference source type {0} is unsupported")]
    UnsupportedTransformedSourceType(String),
    #[error("reference cache path is not UTF-8")]
    NonUtf8CachePath,
    #[error("configured references must be an object")]
    ReferencesNotObject,
    #[error("configured reference name is invalid")]
    InvalidConfiguredName,
    #[error("{0}")]
    Catalog(#[from] grapt_extensions::CatalogError),
    #[error("{0}")]
    PluginCatalog(#[from] grapt_extensions::claude_plugin::CatalogError),
    #[error("{0}")]
    Path(#[from] CatalogPathError),
    #[error("reference path is not UTF-8")]
    NonUtf8ReferencePath,
    #[error("reference has no local path or repository")]
    MissingPathOrRepository,
    #[error("reference branch is not a string")]
    BranchNotString,
    #[error("reference repository exceeds its bound")]
    RepositoryTooLong,
    #[error("reference repository URL is invalid")]
    InvalidRepositoryUrl,
    #[error("file repository references are not remote sources")]
    FileRepositoryUnsupported,
    #[error("reference repository has no host")]
    MissingRepositoryHost,
    #[error("reference repository must name a host/path or owner/repo")]
    InvalidRepositorySpecifier,
    #[error("reference repository contains an unsafe cache path segment")]
    UnsafeCachePathSegment,
    #[error("reference branch is invalid")]
    InvalidBranch,
    #[error("reference cache path exceeds its bound")]
    CachePathTooLong,
}

/// What a catalog read needs from the plugin host: the profile its sources
/// head from, and the current plugins' transform of one catalog domain.
pub(crate) trait CatalogHost: Send + Sync {
    type Error: std::fmt::Display + Send;

    /// The profile whose `grapt.jsonc` heads every reader's sources.
    fn service_root(&self) -> &Path;

    /// Whether this host serves an ephemeral runtime, which has no durable
    /// profile to read project memory against.
    fn is_ephemeral_runtime(&self) -> bool;

    /// The current plugins' transform of `draft` for `domain`, or `draft`
    /// unchanged when no plugin generation is active.
    fn transform(
        &self,
        domain: &'static str,
        draft: Value,
    ) -> impl Future<Output = Result<Value, Self::Error>> + Send;
}

pub(crate) fn transformed_response<T: DeserializeOwned + Send + 'static>(
    catalog: Arc<CatalogProjection>,
    plugins: impl CatalogHost + 'static,
    query: ProjectCurrentLocationQueryDto,
    kind: Kind,
) -> ApplicationFuture<T, InvalidRequestErrorDto> {
    Box::pin(async move {
        let location = locations::resolve(&catalog, &query)
            .await
            .map_err(invalid)?;
        let sources =
            CatalogSources::discover(&catalog.directory, &location.directory).map_err(invalid)?;
        let mut warnings = Vec::new();
        let data = match kind {
            Kind::Skills => {
                let catalog = current_skills_typed(&plugins, Path::new(&location.directory))
                    .await
                    .map_err(invalid)?;
                warnings = catalog.warnings;
                catalog.entries
            }
            Kind::References => {
                let items = reference_draft(&sources).map_err(invalid)?;
                let transformed = plugins
                    .transform("reference", json!({"items":items}))
                    .await
                    .map_err(invalid)?;
                let items = transformed["items"]
                    .as_array()
                    .ok_or_else(|| invalid("plugin reference transform removed the source list"))?;
                references_from_draft(&sources, items).map_err(invalid)?
            }
            Kind::Commands => {
                return Err(invalid(
                    "command transforms use the resolved command draft path",
                ))
            }
        };
        let mut value = json!({"location": location.wire(), "data": data});
        if !warnings.is_empty() {
            value["warnings"] = json!(warnings);
        }
        decode(value).map_err(invalid)
    })
}

/// The skill catalog for `directory`, after plugin transforms. The HTTP catalog,
/// the model's skill guidance and the skill tool all read this one list.
pub(crate) async fn current_skills_typed(
    plugins: &impl CatalogHost,
    directory: &Path,
) -> Result<SkillCatalog, SkillCatalogError> {
    let sources = CatalogSources::discover(plugins.service_root(), directory)?;
    let (source_values, installed_roots) = skill_sources_with_installs(&sources, directory)?;
    let transformed = plugins
        .transform("skill", json!({"sources":source_values}))
        .await
        .map_err(|error| SkillCatalogError::Transform(error.to_string()))?;
    let transformed = transformed["sources"]
        .as_array()
        .ok_or(SkillCatalogError::MissingTransformedSources)?;
    skills_from_sources(
        &host_containment(&source_values, &installed_roots, transformed),
        false,
    )
}

/// String-error bridge kept until `tools/skill.rs` adopts `current_skills_typed`.
pub(crate) async fn current_skills(
    plugins: &impl CatalogHost,
    directory: &Path,
) -> Result<SkillCatalog, String> {
    current_skills_typed(plugins, directory)
        .await
        .map_err(|error| error.to_string())
}

/// Only host-discovered directories and verified installed plugin roots can
/// authorize a filesystem read. A transform can select sources and supply
/// embedded skills, but it cannot grant a path or change containment.
pub(super) fn host_containment(
    original: &[Value],
    installed_roots: &[PathBuf],
    transformed: &[Value],
) -> Vec<Value> {
    let mut directories = BTreeMap::new();
    for source in original
        .iter()
        .filter(|source| source["type"] == "directory")
    {
        if let Some(path) = source["path"].as_str() {
            let containment = source["containment"].as_str();
            let grant = directories.entry(path).or_insert(containment);
            *grant = grant.or(containment);
        }
    }
    transformed
        .iter()
        .map(|source| {
            if source["type"] != "directory" {
                return source.clone();
            }
            let Some(path) = source["path"].as_str() else {
                return json!({"type":"ungranted"});
            };
            let installed = installed_roots.iter().find_map(|root| {
                let relative = Path::new(path).strip_prefix(root).ok()?;
                relative
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
                    .then_some(root.to_str()?)
            });
            match installed
                .map(Some)
                .or_else(|| directories.get(path).copied())
            {
                Some(Some(root)) => json!({"type":"directory","path":path,"containment":root}),
                Some(None) => json!({"type":"directory","path":path}),
                None => json!({"type":"ungranted"}),
            }
        })
        .collect()
}
