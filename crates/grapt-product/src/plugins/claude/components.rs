//! Interpret only the accepted prompt capability set from captured package bytes.
use super::*;
use grapt_extensions::catalog_markdown;
use grapt_extensions::legacy_names::{LEGACY_SKILL_AUTOINVOKE, LEGACY_SKILL_SLASH};
use grapt_plugin::claude::CommandSource;
use serde_json::json;
use yaml_rust2::Yaml;

struct Prompt {
    name: String,
    path: String,
    body: String,
    description: String,
    hint: String,
    slash: bool,
    autoinvoke: bool,
}
pub(crate) fn validate(snapshot: &Snapshot, entry: &Value) -> Result<Manifest, ComponentError> {
    for path in snapshot.files.keys().chain(snapshot.directories.iter()) {
        let first = path.split('/').next().unwrap_or("");
        if ["output-styles", "themes", "monitors", "bin", "workflows"].contains(&first)
            || ["settings.json", ".mcp.json", ".lsp.json"].contains(&path.as_str())
        {
            return Err(ComponentError::UnsupportedComponent(first.to_owned()));
        }
    }
    let manifest = Manifest::parse(snapshot.bytes(".claude-plugin/plugin.json"), entry)?;
    for path in &manifest.required_paths {
        if !snapshot.contains(path) {
            return Err(ComponentError::DeclaredPathMissing);
        }
    }
    let _ = super::hooks::documents(snapshot, &manifest)?;
    let _ = skill_prompts(snapshot, &manifest)?;
    let _ = command_prompts(snapshot, &manifest)?;
    validate_agents(snapshot, &manifest)?;
    Ok(manifest)
}
fn markdown(snapshot: &Snapshot, path: &str, name: String) -> Result<Prompt, ComponentError> {
    let bytes = snapshot
        .bytes(path)
        .ok_or(ComponentError::MarkdownMissing)?;
    if bytes.len() > 256 * 1024 {
        return Err(ComponentError::MarkdownSize);
    }
    let text = std::str::from_utf8(bytes).map_err(ComponentError::MarkdownEncoding)?;
    let document = catalog_markdown::parse(text)?;
    prompt(document.metadata, document.content, path, name)
}
fn prompt(
    metadata: Yaml,
    body: String,
    path: &str,
    name: String,
) -> Result<Prompt, ComponentError> {
    if body.len() > 65536 {
        return Err(ComponentError::PromptSize);
    }
    let fields = metadata
        .as_hash()
        .ok_or(ComponentError::FrontmatterObject)?;
    for key in fields.keys() {
        let key = key.as_str().ok_or(ComponentError::FrontmatterKey)?;
        if ![
            "name",
            "description",
            "license",
            "argument-hint",
            "user-invocable",
            "disable-model-invocation",
            "metadata",
        ]
        .contains(&key)
        {
            return Err(ComponentError::UnsupportedFrontmatter(key.to_owned()));
        }
    }
    validate_body(&body)?;
    let field = |name| grapt_extensions::catalog_yaml::yaml_field(&metadata, name);
    let text = |name| {
        field(name)
            .map(|v| v.as_str().ok_or(ComponentError::FrontmatterText))
            .transpose()
    };
    let boolean = |name, default| {
        field(name)
            .map(|v| v.as_bool().ok_or(ComponentError::InvocationFlag))
            .transpose()
            .map(|v| v.unwrap_or(default))
    };
    let description = text("description")?.unwrap_or("").to_owned();
    let hint = text("argument-hint")?.unwrap_or("").to_owned();
    let _ = text("license")?;
    if description.len() > 8192 || hint.len() > 8192 {
        return Err(ComponentError::MetadataSize);
    }
    let mut slash = true;
    let mut autoinvoke = true;
    if let Some(value) = field("metadata") {
        let map = value.as_hash().ok_or(ComponentError::MetadataObject)?;
        // A skill written before the rename keeps its legacy key; the current
        // key wins when both are present.
        for (name, legacy, target) in [
            ("grapt/slash", LEGACY_SKILL_SLASH, &mut slash),
            ("grapt/autoinvoke", LEGACY_SKILL_AUTOINVOKE, &mut autoinvoke),
        ] {
            if let Some(value) = map
                .get(&Yaml::String(name.into()))
                .or_else(|| map.get(&Yaml::String(legacy.into())))
            {
                *target = match value {
                    Yaml::Boolean(v) => *v,
                    Yaml::String(v) if v == "true" => true,
                    Yaml::String(v) if v == "false" => false,
                    _ => return Err(ComponentError::InvocationMetadata),
                };
            }
        }
    }
    slash = boolean("user-invocable", slash)?;
    autoinvoke = !boolean("disable-model-invocation", !autoinvoke)?;
    let name = text("name")?.unwrap_or(&name).to_owned();
    Name::new(&name)?;
    Ok(Prompt {
        name,
        path: path.to_owned(),
        body,
        description,
        hint,
        slash,
        autoinvoke,
    })
}
pub(crate) fn validate_body(body: &str) -> Result<(), ComponentError> {
    if body.contains("!`")
        || body
            .lines()
            .any(|line| line.trim_start().starts_with("```!"))
    {
        return Err(ComponentError::ShellInterpolation);
    }
    let mut rest = body;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            if after.starts_with("CLAUDE_") || after.starts_with("user_config.") {
                return Err(ComponentError::UnclosedVariable);
            }
            break;
        };
        let key = &after[..end];
        if (key.starts_with("CLAUDE_") || key.starts_with("user_config."))
            && ![
                "CLAUDE_PLUGIN_ROOT",
                "CLAUDE_PLUGIN_DATA",
                "CLAUDE_PROJECT_DIR",
            ]
            .contains(&key)
        {
            return Err(ComponentError::UnsupportedVariable);
        }
        rest = &after[end + 1..];
    }
    Ok(())
}
fn skill_prompts(snapshot: &Snapshot, manifest: &Manifest) -> Result<Vec<Prompt>, ComponentError> {
    let mut result = BTreeMap::new();
    let mut selected = std::collections::BTreeSet::new();
    for root in &manifest.skills {
        let prefix = root.to_string_lossy().replace('\\', "/");
        for path in snapshot.files.keys() {
            if (prefix.is_empty() || path.starts_with(&format!("{prefix}/")))
                && path.ends_with("/SKILL.md")
            {
                selected.insert(path.clone());
            }
            if prefix.is_empty() && path == "SKILL.md" {
                selected.insert(path.clone());
            }
        }
    }
    if manifest.root_skill
        && !snapshot.directories.contains("skills")
        && snapshot.bytes("SKILL.md").is_some()
    {
        selected.insert("SKILL.md".into());
    }
    for path in selected {
        let fallback = Path::new(&path)
            .parent()
            .and_then(Path::file_name)
            .and_then(|v| v.to_str())
            .unwrap_or(manifest.name.as_str());
        let prompt = markdown(snapshot, &path, fallback.to_owned())?;
        if result.insert(prompt.name.clone(), prompt).is_some() {
            return Err(ComponentError::DuplicateSkill);
        }
    }
    if result.len() > 128 {
        return Err(ComponentError::SkillLimit);
    }
    Ok(result.into_values().collect())
}
fn command_prompts(
    snapshot: &Snapshot,
    manifest: &Manifest,
) -> Result<Vec<Prompt>, ComponentError> {
    let mut result = BTreeMap::new();
    for source in &manifest.commands {
        let prompts = match source {
            CommandSource::Path(path) => {
                let prefix = path.to_string_lossy().replace('\\', "/");
                let mut prompts = Vec::new();
                for key in snapshot.files.keys() {
                    if key == &prefix || key.starts_with(&format!("{prefix}/")) {
                        if !key.ends_with(".md") {
                            continue;
                        }
                        let relative = if key == &prefix {
                            Path::new(key)
                                .file_stem()
                                .and_then(|v| v.to_str())
                                .ok_or(ComponentError::CommandNameMissing)?
                        } else {
                            key.strip_prefix(&format!("{prefix}/"))
                                .ok_or(ComponentError::CommandOutsideRoot)?
                                .strip_suffix(".md")
                                .ok_or(ComponentError::CommandNotMarkdown)?
                        };
                        let mut value = markdown(snapshot, key, "command".into())?;
                        // Command paths determine identity; a skill-style name is presentation only.
                        value.name = relative.replace('/', ":");
                        prompts.push(value);
                    }
                }
                prompts
            }
            CommandSource::Inline {
                name,
                content,
                description,
                hint,
            } => {
                let mut value = prompt(
                    Yaml::Hash(Default::default()),
                    content.clone(),
                    ".claude-plugin/plugin.json",
                    name.as_str().to_owned(),
                )?;
                value.description = description.clone().unwrap_or_default();
                value.hint = hint.clone().unwrap_or_default();
                vec![value]
            }
            CommandSource::File {
                name,
                path,
                description,
                hint,
            } => {
                let mut value = markdown(
                    snapshot,
                    &path.to_string_lossy().replace('\\', "/"),
                    name.as_str().to_owned(),
                )?;
                value.name = name.as_str().to_owned();
                if let Some(description) = description {
                    value.description = description.clone();
                }
                if let Some(hint) = hint {
                    value.hint = hint.clone();
                }
                vec![value]
            }
        };
        for prompt in prompts {
            if result.insert(prompt.name.clone(), prompt).is_some() {
                return Err(ComponentError::DuplicateCommand);
            }
        }
        if result.len() > 128 {
            return Err(ComponentError::CommandLimit);
        }
    }
    Ok(result.into_values().collect())
}
pub(crate) fn paths(plugin: &Loaded, project: &Path) -> Value {
    let text = |path: &Path| path.to_string_lossy().replace('\\', "/");
    json!({"root":text(&plugin.installation.root),"data":text(&plugin.data),"project":text(project)})
}
pub(crate) fn expand(body: &str, paths: &Value) -> Result<String, ComponentError> {
    let mut rest = body;
    let mut output = String::new();
    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            output.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let key = match &after[..end] {
            "CLAUDE_PLUGIN_ROOT" => Some("root"),
            "CLAUDE_PLUGIN_DATA" => Some("data"),
            "CLAUDE_PROJECT_DIR" => Some("project"),
            _ => None,
        };
        if let Some(key) = key {
            output.push_str(paths[key].as_str().ok_or(ComponentError::MalformedPaths)?);
        } else {
            output.push_str(&rest[start..start + end + 3]);
        }
        rest = &after[end + 1..];
        if output.len() > 65536 {
            return Err(ComponentError::ExpandedSize);
        }
    }
    output.push_str(rest);
    if output.len() > 65536 {
        return Err(ComponentError::ExpandedSize);
    }
    Ok(output)
}

pub(crate) fn skills(sources: &CatalogSources) -> Result<(Vec<Value>, Vec<PathBuf>), CatalogError> {
    let mut result = Vec::new();
    let mut roots = Vec::new();
    let project = crate::locations::repository_root(&sources.directory)
        .map_err(CatalogError::Project)?
        .unwrap_or(&sources.directory);
    for plugin in loaded(sources)? {
        let paths = paths(&plugin, project);
        for prompt in skill_prompts(&plugin.snapshot, &plugin.manifest)? {
            let id = format!("{}:{}", plugin.manifest.name.as_str(), prompt.name);
            result.push(json!({"type":"embedded","claude":true,"skill":{"id":id,"name":id,"description":prompt.description,"slash":prompt.slash,"autoinvoke":prompt.autoinvoke,"location":plugin.installation.root.join(&prompt.path),"content":expand(&prompt.body,&paths)?}}));
        }
        roots.push(plugin.installation.root);
    }
    Ok((result, roots))
}
pub(crate) fn commands(sources: &CatalogSources) -> Result<Vec<Value>, CatalogError> {
    let mut result = Vec::new();
    let project = crate::locations::repository_root(&sources.directory)
        .map_err(CatalogError::Project)?
        .unwrap_or(&sources.directory);
    for plugin in loaded(sources)? {
        let paths = paths(&plugin, project);
        let mut prompts = BTreeMap::new();
        for prompt in command_prompts(&plugin.snapshot, &plugin.manifest)? {
            if prompt.slash {
                prompts.insert(prompt.name.clone(), prompt);
            }
        }
        for prompt in skill_prompts(&plugin.snapshot, &plugin.manifest)? {
            if prompt.slash {
                prompts.entry(prompt.name.clone()).or_insert(prompt);
            }
        }
        for prompt in prompts.into_values() {
            let name = format!("{}:{}", plugin.manifest.name.as_str(), prompt.name);
            let description = format!("{} {}", prompt.description, prompt.hint);
            let description = description.trim();
            if name.len() > 512
                || name.chars().any(|ch| ch.is_whitespace() || ch.is_control())
                || name.split(':').any(str::is_empty)
                || description.len() > 8192
            {
                return Err(CatalogError::CommandContract);
            }
            result.push(json!({"name":name,"template":prompt.body,"description":description,"_origin":"user","_source":plugin.installation.root.join(&prompt.path),"_claude":paths}));
        }
    }
    Ok(result)
}

pub(crate) fn activate_skill(
    service: &Path,
    directory: &Path,
    id: &str,
    arguments: &str,
) -> Result<Option<String>, CatalogError> {
    if !id.contains(':') {
        return Ok(None);
    }
    let sources =
        CatalogSources::discover(service, directory).map_err(CatalogError::Configuration)?;
    activate_skill_from_sources(&sources, id, arguments)
}
pub(super) fn activate_skill_from_sources(
    sources: &CatalogSources,
    id: &str,
    arguments: &str,
) -> Result<Option<String>, CatalogError> {
    let project = crate::locations::repository_root(&sources.directory)
        .map_err(CatalogError::Project)?
        .unwrap_or(&sources.directory);
    for plugin in loaded(sources)? {
        if !id.starts_with(&format!("{}:", plugin.manifest.name.as_str())) {
            continue;
        }
        for prompt in skill_prompts(&plugin.snapshot, &plugin.manifest)? {
            if id != format!("{}:{}", plugin.manifest.name.as_str(), prompt.name) {
                continue;
            }
            if !prompt.autoinvoke {
                return Err(CatalogError::ManualInvocation);
            }
            let paths = paths(&plugin, project);
            let context = grapt_plugin::claude::prompt::Paths {
                root: paths["root"].as_str().ok_or(CatalogError::RootAbsent)?,
                data: paths["data"].as_str().ok_or(CatalogError::DataAbsent)?,
                project: paths["project"]
                    .as_str()
                    .ok_or(CatalogError::ProjectAbsent)?,
            };
            return grapt_plugin::claude::prompt::expand_typed(&prompt.body, arguments, &context)
                .map(Some)
                .map_err(CatalogError::PromptExpansion);
        }
    }
    Ok(None)
}

pub(crate) fn agent_definitions(
    snapshot: &Snapshot,
    manifest: &Manifest,
    aliases: &BTreeMap<String, String>,
    paths: Option<&Value>,
) -> Result<BTreeMap<String, (crate::agent_spec::Definition, Vec<String>)>, ComponentError> {
    let paths_to_read: std::collections::BTreeSet<_> = match &manifest.agents {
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
        let document = catalog_markdown::parse(text)?;
        validate_body(&document.content)?;
        let body = match paths {
            Some(paths) => expand(&document.content, paths)?,
            None => document.content,
        };
        let (mut definition, notes) = crate::agent_spec::claude_plugin::parse(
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
                if !crate::agent_spec::valid_name(&definition.name) {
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

fn validate_agents(snapshot: &Snapshot, manifest: &Manifest) -> Result<(), ComponentError> {
    agent_definitions(snapshot, manifest, &BTreeMap::new(), None).map(|_| ())
}
