//! Captured plugin declarations enter the ordinary user-owned hook planner.
use super::*;
use crate::dogfood::catalog_config::CatalogDocument;
use components::ComponentError;
use grapt_plugin::claude::HookSource;
use std::collections::BTreeSet;

/// The directories one installed package exposes to its hook commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Context {
    pub root: PathBuf,
    pub data: PathBuf,
    pub project: PathBuf,
}
impl Context {
    pub(crate) fn environment(&self) -> [(&'static str, String); 3] {
        [
            ("CLAUDE_PLUGIN_ROOT", presentation(&self.root)),
            ("CLAUDE_PLUGIN_DATA", presentation(&self.data)),
            ("CLAUDE_PROJECT_DIR", presentation(&self.project)),
        ]
    }
}

fn presentation(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if let Some(unc) = text.strip_prefix("//?/UNC/") {
        format!("//{unc}")
    } else {
        text.strip_prefix("//?/").unwrap_or(&text).to_owned()
    }
}

pub(super) fn documents(
    snapshot: &Snapshot,
    manifest: &Manifest,
) -> Result<Vec<(String, Value)>, ComponentError> {
    let mut documents = Vec::new();
    let mut paths = BTreeSet::new();
    for (index, source) in manifest.hooks.iter().enumerate() {
        let (name, value) = match source {
            HookSource::Path(path) => {
                let key = path.to_string_lossy().replace('\\', "/");
                if !paths.insert(key.clone()) {
                    continue;
                }
                let Some(bytes) = snapshot.bytes(&key) else {
                    // Only the implicit conventional source is optional.
                    if index == 0 {
                        continue;
                    }
                    return Err(ComponentError::HookFileMissing);
                };
                let mut value = grapt_plugin::claude::document(bytes)?;
                let object = value
                    .as_object_mut()
                    .ok_or(ComponentError::HookFileObject)?;
                if object
                    .keys()
                    .any(|key| !["hooks", "description", "$schema"].contains(&key.as_str()))
                {
                    return Err(ComponentError::HookFileField);
                }
                let hooks = object.remove("hooks").ok_or(ComponentError::HookWrapper)?;
                (key, hooks)
            }
            HookSource::Inline(value) => (
                format!(".claude-plugin/plugin.json#hooks-{index}"),
                value.clone(),
            ),
        };
        if !value.is_object() {
            return Err(ComponentError::HookEventObject);
        }
        for (event, groups) in value.as_object().ok_or(ComponentError::HookEventObject)? {
            if ["PreToolUse", "PostToolUse", "PermissionRequest"].contains(&event.as_str()) {
                return Err(ComponentError::ToolHook);
            }
            if groups.as_array().is_some_and(|groups| {
                groups.iter().any(|group| {
                    group
                        .get("matcher")
                        .is_some_and(|matcher| matcher.as_str() != Some(""))
                })
            }) {
                return Err(ComponentError::LifecycleMatcher);
            }
        }
        documents.push((name, value));
    }
    Ok(documents)
}

pub(crate) fn load(
    sources: &CatalogSources,
) -> Result<Vec<(CatalogDocument, Context)>, CatalogError> {
    let project = crate::dogfood::locations::repository_root(&sources.directory)
        .map_err(CatalogError::Project)?
        .unwrap_or(&sources.directory);
    let mut result = Vec::new();
    for plugin in loaded(sources)? {
        for (name, hooks) in documents(&plugin.snapshot, &plugin.manifest)? {
            let bytes = serde_json::to_vec(&serde_json::json!({"hooks":hooks}))
                .map_err(CatalogError::HookEncode)?;
            let value = grapt_config::decode(
                &bytes,
                crate::dogfood::catalog_config::bounds().map_err(CatalogError::Bounds)?,
            )
            .map_err(CatalogError::HookBounds)?
            .into_value();
            result.push((
                CatalogDocument {
                    directory: project.to_path_buf(),
                    source: plugin
                        .installation
                        .root
                        .join(name)
                        .to_string_lossy()
                        .into_owned(),
                    origin: grapt_plugin::PluginOrigin::UserGlobal,
                    value,
                },
                Context {
                    root: plugin.installation.root.clone(),
                    data: plugin.data.clone(),
                    project: project.to_path_buf(),
                },
            ));
        }
    }
    Ok(result)
}
