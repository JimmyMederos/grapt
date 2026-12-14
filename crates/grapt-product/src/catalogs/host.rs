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
                let catalog = current_skills(&plugins, Path::new(&location.directory))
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
pub(crate) async fn current_skills(
    plugins: &impl CatalogHost,
    directory: &Path,
) -> Result<SkillCatalog, String> {
    let sources = CatalogSources::discover(plugins.service_root(), directory)
        .map_err(|error| error.to_string())?;
    let (source_values, installed_roots) =
        skill_sources_with_installs(&sources, directory).map_err(|error| error.to_string())?;
    let transformed = plugins
        .transform("skill", json!({"sources":source_values}))
        .await
        .map_err(|error| error.to_string())?;
    let transformed = transformed["sources"]
        .as_array()
        .ok_or_else(|| "plugin skill transform removed the source list".to_owned())?;
    skills_from_sources(
        &host_containment(&source_values, &installed_roots, transformed),
        false,
    )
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
