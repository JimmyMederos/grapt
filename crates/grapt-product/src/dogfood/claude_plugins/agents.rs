//! Captured agent files feed the existing role catalog, never a second runtime.
use super::super::agent_definitions::{claude_plugin, Definition};
use super::*;
use components::ComponentError;
use std::collections::BTreeSet;

pub(in crate::dogfood) struct Layer {
    pub definitions: BTreeMap<String, (Definition, Vec<String>)>,
    pub root: PathBuf,
}

fn definitions(
    snapshot: &Snapshot,
    manifest: &Manifest,
    aliases: &BTreeMap<String, String>,
    paths: Option<&Value>,
) -> Result<BTreeMap<String, (Definition, Vec<String>)>, ComponentError> {
    let paths_to_read: BTreeSet<_> = match &manifest.agents {
        Some(paths) => paths
            .iter()
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .collect(),
        None => snapshot
            .files
            .keys()
            .filter(|path| path.starts_with("agents/") && path.ends_with(".md"))
            .cloned()
            .collect(),
    };
    if paths_to_read.len() > 64 {
        return Err(ComponentError::AgentLimit);
    }
    let mut definitions = BTreeMap::new();
    for path in paths_to_read {
        let bytes = snapshot.bytes(&path).ok_or(ComponentError::AgentMissing)?;
        if bytes.len() > 256 * 1024 {
            return Err(ComponentError::AgentSize);
        }
        let text = std::str::from_utf8(bytes).map_err(ComponentError::AgentEncoding)?;
        let document = crate::dogfood::catalog_markdown::parse(text)?;
        components::validate_body(&document.content)?;
        let body = match paths {
            Some(paths) => components::expand(&document.content, paths)?,
            None => document.content,
        };
        let (mut definition, notes) = claude_plugin::parse(
            &document.metadata,
            &body,
            Path::new(&path),
            manifest.name.as_str(),
            aliases,
        )
        .map_err(ComponentError::Agent)?;
        if manifest.agents.is_none() {
            if let Some((folders, _)) = path
                .strip_prefix("agents/")
                .and_then(|path| path.rsplit_once('/'))
            {
                let leaf = definition
                    .name
                    .strip_prefix(&format!("{}:", manifest.name.as_str()))
                    .ok_or(ComponentError::AgentNamespace)?;
                definition.name = format!(
                    "{}:{}:{leaf}",
                    manifest.name.as_str(),
                    folders.replace('/', ":")
                );
                if !super::super::agent_definitions::valid_name(&definition.name) {
                    return Err(ComponentError::AgentNameBound);
                }
            }
        }
        if definitions
            .insert(definition.name.clone(), (definition, notes))
            .is_some()
        {
            return Err(ComponentError::DuplicateAgent);
        }
    }
    Ok(definitions)
}

pub(super) fn validate(snapshot: &Snapshot, manifest: &Manifest) -> Result<(), ComponentError> {
    definitions(snapshot, manifest, &BTreeMap::new(), None).map(|_| ())
}

pub(in crate::dogfood) fn load(
    sources: &CatalogSources,
    aliases: &BTreeMap<String, String>,
) -> Result<Vec<Layer>, CatalogError> {
    let project = super::super::locations::repository_root(&sources.directory)
        .map_err(CatalogError::Project)?
        .unwrap_or(&sources.directory);
    let mut layers = Vec::new();
    for plugin in loaded(sources)? {
        let paths = components::paths(&plugin, project);
        let definitions = definitions(&plugin.snapshot, &plugin.manifest, aliases, Some(&paths))?;
        if !definitions.is_empty() {
            layers.push(Layer {
                definitions,
                root: plugin.installation.root,
            });
        }
    }
    Ok(layers)
}
