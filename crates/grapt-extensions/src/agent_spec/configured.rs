//! Ordered native Markdown, TOML and configuration-defined agent layers.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::{files, install_layer, AgentSpecError, Definition, Mode, Source, MAX_AGENTS};
use crate::{CatalogSources, CommandSource};

#[derive(Debug)]
pub struct ConfiguredLayers<'a> {
    pub definitions: &'a mut BTreeMap<String, Definition>,
    pub roots: &'a mut Vec<PathBuf>,
    pub sources: &'a mut BTreeMap<String, Source>,
    pub notes: &'a mut BTreeMap<String, Vec<String>>,
}

struct Patch {
    description: Option<String>,
    system: Option<String>,
    model: Option<String>,
    tools: Option<BTreeSet<String>>,
    color: Option<String>,
    mode: Option<Mode>,
    steps: Option<std::num::NonZeroU32>,
    disabled: Option<bool>,
    hidden: Option<bool>,
}

fn apply(
    name: &str,
    patch: Value,
    previous: Option<&Definition>,
) -> Result<Definition, AgentSpecError> {
    let Value::Object(mut fields) = patch else {
        return Err(AgentSpecError::Validation(
            "agent definition must be an object",
        ));
    };
    for (field, value) in &fields {
        if !matches!(
            field.as_str(),
            "description"
                | "system"
                | "developer_instructions"
                | "model"
                | "tools"
                | "color"
                | "mode"
                | "steps"
                | "disabled"
                | "hidden"
        ) {
            return Err(AgentSpecError::UnknownField(field.clone()));
        }
        if value.is_null() {
            return Err(AgentSpecError::NullField(field.clone()));
        }
    }
    if let Some(value) = fields.remove("developer_instructions") {
        if fields.insert("system".into(), value).is_some() {
            return Err(AgentSpecError::Validation(
                "agent system and developer_instructions name the same field; choose one",
            ));
        }
    }
    let patch = Patch {
        description: field(&mut fields, "description")?,
        system: field(&mut fields, "system")?,
        model: field(&mut fields, "model")?,
        tools: field(&mut fields, "tools")?,
        color: field(&mut fields, "color")?,
        mode: field(&mut fields, "mode")?,
        steps: field(&mut fields, "steps")?,
        disabled: field(&mut fields, "disabled")?,
        hidden: field(&mut fields, "hidden")?,
    };
    let mut definition = previous.cloned().unwrap_or_else(|| Definition {
        name: name.to_owned(),
        description: "Custom agent.".to_owned(),
        developer_instructions: "Carry out the assigned task.".to_owned(),
        model: None,
        tools: None,
        color: None,
        mode: Mode::All,
        steps: None,
        disabled: false,
        hidden: false,
    });
    if let Some(value) = patch.description {
        definition.description = value;
    }
    if let Some(value) = patch.system {
        definition.developer_instructions = value;
    }
    if let Some(value) = patch.model {
        definition.model = Some(value);
    }
    if let Some(value) = patch.tools {
        definition.tools = Some(value);
    }
    if let Some(value) = patch.color {
        definition.color = Some(value);
    }
    if let Some(value) = patch.mode {
        definition.mode = value;
    }
    if let Some(value) = patch.steps {
        definition.steps = Some(value);
    }
    if let Some(value) = patch.disabled {
        definition.disabled = value;
    }
    if let Some(value) = patch.hidden {
        definition.hidden = value;
    }
    definition.validate()?;
    Ok(definition)
}

fn field<T: serde::de::DeserializeOwned>(
    fields: &mut serde_json::Map<String, Value>,
    name: &'static str,
) -> Result<Option<T>, AgentSpecError> {
    fields
        .remove(name)
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|source| AgentSpecError::FieldDecode { name, source })
        })
        .transpose()
}

pub fn load(
    layers: &mut ConfiguredLayers<'_>,
    sources: &CatalogSources,
    capture: &mut files::Capture,
) -> Result<(), AgentSpecError> {
    let mut directories = 0;
    for source in &sources.command_sources {
        let (layer, origin, narrow) = match source {
            CommandSource::Directory(directory) => {
                let roots = [directory.join("agent"), directory.join("agents")];
                layers.roots.extend(roots.iter().cloned());
                let narrow = directories > 0;
                // A project directory that is itself a link would load
                // definitions from wherever it points.
                match std::fs::symlink_metadata(directory) {
                    Ok(metadata) if narrow && crate::authority_path::linked(&metadata) => {
                        return Err(AgentSpecError::LinkedDirectory(directory.clone()));
                    }
                    Err(source) if narrow && source.kind() != std::io::ErrorKind::NotFound => {
                        return Err(AgentSpecError::PathIo {
                            path: directory.clone(),
                            source,
                        });
                    }
                    Ok(_) | Err(_) => {}
                }
                let layer = native_layer(layers.definitions, &roots, capture, narrow)?;
                directories += 1;
                (
                    layer,
                    if narrow {
                        Source::Project
                    } else {
                        Source::User
                    },
                    narrow,
                )
            }
            CommandSource::Document(index) => {
                let document = sources
                    .documents
                    .get(*index)
                    .ok_or(AgentSpecError::Validation(
                        "agent configuration document is absent",
                    ))?;
                let mut layer = BTreeMap::new();
                if let Some(agents) = document.value.get("agents") {
                    let agents = agents.value().as_object().ok_or_else(|| {
                        AgentSpecError::DocumentRefusal(
                            document.refusal("agents must be an object"),
                        )
                    })?;
                    for (name, value) in agents {
                        let name = name.value().as_str();
                        if name == "modelAliases" {
                            continue;
                        }
                        let patch = crate::config_json(value.value())?;
                        let definition =
                            apply(name, patch, layers.definitions.get(name)).map_err(|reason| {
                                AgentSpecError::DocumentRefusal(
                                    document.refusal(&reason.to_string()),
                                )
                            })?;
                        layer.insert(name.to_owned(), (definition, Vec::new()));
                    }
                }
                let narrow = !crate::user_owned(document.origin);
                (
                    layer,
                    if narrow {
                        Source::Project
                    } else {
                        Source::User
                    },
                    narrow,
                )
            }
        };
        install_layer(
            layers.definitions,
            layers.sources,
            layers.notes,
            layer,
            origin,
            narrow,
        )
        .map_err(|reason| match source {
            CommandSource::Directory(directory) => AgentSpecError::PathError {
                path: directory.clone(),
                source: Box::new(reason),
            },
            CommandSource::Document(index) => AgentSpecError::DocumentRefusal(
                sources.documents[*index].refusal(&reason.to_string()),
            ),
        })?;
        if layers.definitions.len() > MAX_AGENTS {
            return Err(AgentSpecError::Validation(
                "agent catalog exceeds 64 definitions",
            ));
        }
    }
    Ok(())
}

fn read_toml(path: &Path, total: &mut usize) -> Result<Value, AgentSpecError> {
    let text = files::read_text(path, total)?;
    let value: toml::Value = toml::from_str(&text).map_err(|source| AgentSpecError::Toml {
        path: path.to_path_buf(),
        source: Box::new(source),
    })?;
    serde_json::to_value(value).map_err(|source| AgentSpecError::TomlJson {
        path: path.to_path_buf(),
        source,
    })
}

fn read(
    path: &Path,
    definitions: &BTreeMap<String, Definition>,
    total: &mut usize,
    narrow: bool,
) -> Result<Definition, AgentSpecError> {
    let mut capture = || -> Result<Definition, AgentSpecError> {
        let mut patch = if path
            .extension()
            .is_some_and(|extension| extension == "toml")
        {
            read_toml(path, total)?
        } else {
            let (metadata, body) = files::read_markdown(path, total)?;
            let mut patch = crate::catalog_yaml::yaml_json(&metadata)?;
            if patch.is_null() {
                patch = json!({});
            }
            let fields = patch.as_object_mut().ok_or(AgentSpecError::Validation(
                "agent frontmatter must be an object",
            ))?;
            if !body.trim().is_empty() {
                if fields.contains_key("system") || fields.contains_key("developer_instructions") {
                    return Err(AgentSpecError::Validation(
                        "agent instructions must use either the Markdown body or a frontmatter field",
                    ));
                }
                fields.insert("system".to_owned(), json!(body));
            }
            patch
        };
        let fields = patch.as_object_mut().ok_or(AgentSpecError::Validation(
            "agent definition must be an object",
        ))?;
        let name = match fields.remove("name") {
            Some(Value::String(name)) => name,
            Some(_) => {
                return Err(AgentSpecError::Validation("agent name must be a string"));
            }
            None => path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or(AgentSpecError::Validation("agent filename must be Unicode"))?
                .to_owned(),
        };
        let previous = definitions.get(&name);
        let definition = apply(&name, patch, previous)?;
        if let Some(previous) = previous.filter(|_| narrow) {
            previous.mode.narrow(definition.mode, &name)?;
        }
        Ok(definition)
    };
    capture().map_err(|source| AgentSpecError::PathError {
        path: path.to_path_buf(),
        source: Box::new(source),
    })
}

fn native_layer(
    definitions: &BTreeMap<String, Definition>,
    roots: &[PathBuf],
    capture: &mut files::Capture,
    narrow: bool,
) -> Result<BTreeMap<String, (Definition, Vec<String>)>, AgentSpecError> {
    let mut layer = BTreeMap::new();
    for root in roots {
        for path in files::collect(
            root,
            &mut capture.entries,
            None,
            !narrow,
            &mut capture.aliases,
        )? {
            let definition = read(&path, definitions, &mut capture.bytes, narrow)?;
            if layer
                .insert(definition.name.clone(), (definition, Vec::new()))
                .is_some()
            {
                return Err(AgentSpecError::DuplicateInRoot {
                    path,
                    root: root.clone(),
                });
            }
        }
    }
    Ok(layer)
}

#[cfg(all(unix, test))]
mod tests {
    use super::{files, read_toml};
    use std::os::unix::fs::symlink;

    #[test]
    fn definition_capture_refuses_links_and_fifos_substituted_after_discovery(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("agent.toml");
        std::fs::write(
            &path,
            "name='worker'\ndescription='Work'\ndeveloper_instructions='Work'\n",
        )?;
        let paths = files::collect(root.path(), &mut 0, None, false, &mut Vec::new())?;
        std::fs::remove_file(&path)?;
        let target = root.path().join("replacement");
        std::fs::write(
            &target,
            "name='worker'\ndescription='Work'\ndeveloper_instructions='Work'\n",
        )?;
        symlink(&target, &path)?;
        assert!(read_toml(&paths[0], &mut 0).is_err());
        std::fs::remove_file(&path)?;
        let status = std::process::Command::new("mkfifo").arg(&path).status()?;
        assert!(status.success());
        assert!(read_toml(&paths[0], &mut 0).is_err());
        Ok(())
    }
}
