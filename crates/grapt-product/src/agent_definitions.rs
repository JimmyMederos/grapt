//! Named specialist definitions.
//! Apache-2.0, Copyright 2025 OpenAI.
//! Modified: bounded Grapt config roots, existing model routing and narrow-only tools.
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use grapt_extensions::agent_spec::{
    claude, configured, files, install_layer, AgentSpecError, Source, MAX_AGENTS,
};
pub(crate) use grapt_extensions::agent_spec::{composed_agent_ids, valid_name, Definition, Mode};
use grapt_extensions::{CatalogEnvironment, CatalogSources};

#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentCatalogError {
    #[error("{0}")]
    Environment(#[from] grapt_extensions::CatalogError),
    #[error("{0}")]
    PluginCatalog(#[from] grapt_extensions::claude_plugin::CatalogError),
    #[error("{0}")]
    PermissionScope(#[from] crate::permission_preset::PermissionConfigError),
    #[error("{0}")]
    Spec(#[from] AgentSpecError),
    #[error("duplicate agent name in {}", .0.display())]
    DuplicateAgentName(PathBuf),
    #[error("{}: {source}", root.display())]
    RootLayer {
        root: PathBuf,
        #[source]
        source: AgentSpecError,
    },
    #[error("agent catalog exceeds 64 definitions")]
    TooManyDefinitions,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentSelectionRefusal {
    #[error("Agent {0} is disabled; choose an enabled agent from the catalog")]
    Disabled(String),
    #[error("Unknown agent: {0}; choose a named agent from the agent catalog")]
    Unknown(String),
    #[error("Agent {name} could not be loaded: {reason}")]
    Invalid { name: String, reason: String },
    #[error(
        "Agent {name} is not available for {}; choose an agent with a matching mode",
        if *child { "subagents" } else { "primary sessions" }
    )]
    ModeUnavailable { name: String, child: bool },
}

pub(super) const PLAN_AGENT: &str = "plan";

struct InstalledLayer {
    definitions: BTreeMap<String, (Definition, Vec<String>)>,
    root: PathBuf,
}

fn load_installed(
    sources: &CatalogSources,
    aliases: &BTreeMap<String, String>,
) -> Result<Vec<InstalledLayer>, grapt_extensions::claude_plugin::CatalogError> {
    let project = crate::locations::repository_root(&sources.directory)
        .map_err(|error| grapt_extensions::claude_plugin::CatalogError::Project(error.to_string()))?
        .unwrap_or(&sources.directory);
    let mut layers = Vec::new();
    for plugin in grapt_extensions::claude_plugin::loaded(sources)? {
        let paths = grapt_extensions::claude_plugin::components::paths(&plugin, project);
        let definitions = grapt_extensions::claude_plugin::components::agent_definitions(
            &plugin.snapshot,
            &plugin.manifest,
            aliases,
            Some(&paths),
        )?;
        if !definitions.is_empty() {
            layers.push(InstalledLayer {
                definitions,
                root: plugin.installation.root,
            });
        }
    }
    Ok(layers)
}

/// The row's visible text: the description plus its diagnostic notes, at
/// most 1024 bytes. Diagnostic space is reserved up front: a long
/// description yields with a visible marker, and no note disappears
/// silently.
fn bounded_row_text(description: &str, notes: Option<&[String]>) -> String {
    const BOUND: usize = 1024;
    const MARKER: &str = "…";
    let notes = notes.unwrap_or_default();
    if notes.is_empty() {
        return truncate_chars(description, BOUND).to_owned();
    }
    let mut full = description.to_owned();
    for note in notes {
        full.push_str("; ");
        full.push_str(note);
    }
    if full.len() <= BOUND {
        return full;
    }
    // The diagnostics keep their text; the description yields, and the
    // marker says where it stopped.
    let tail_len: usize = notes.iter().map(|note| note.len() + 2).sum();
    if tail_len + MARKER.len() >= BOUND {
        // The diagnostics alone fill the row: keep as much of them as fits.
        let budget = BOUND - MARKER.len();
        let mut kept = String::new();
        for note in notes {
            if kept.is_empty() {
                kept.push_str(truncate_chars(note, budget));
            } else if kept.len() + 2 + note.len() <= budget {
                kept.push_str("; ");
                kept.push_str(note);
            } else {
                break;
            }
        }
        kept.push_str(MARKER);
        return kept;
    }
    let description_budget = BOUND - tail_len - MARKER.len();
    let mut kept = truncate_chars(description, description_budget).to_owned();
    kept.push_str(MARKER);
    for note in notes {
        kept.push_str("; ");
        kept.push_str(note);
    }
    kept
}

/// A prefix that never splits a character.
fn truncate_chars(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[derive(Debug)]
pub(crate) struct Catalog {
    pub definitions: BTreeMap<String, Definition>,
    /// Directories are protected too: adding a higher-priority file can change policy.
    pub roots: Vec<PathBuf>,
    /// The winning layer per name, so the TUI can say which one loaded.
    sources: BTreeMap<String, Source>,
    /// One report per name: unknown tools and other dropped frontmatter.
    notes: BTreeMap<String, Vec<String>>,
    /// Per-definition load errors isolated from imported Claude agent files.
    invalid: BTreeMap<String, String>,
}

impl Catalog {
    pub fn read(service: &Path, directory: &Path) -> Result<Self, AgentCatalogError> {
        // Roster and selection must resolve the same built-ins without a home.
        // Prompt execution still requires its separately read catalog sources.
        let Some(environment) = CatalogEnvironment::configured(service)? else {
            return Self::base(
                Vec::new(),
                &BTreeMap::new(),
                Vec::new(),
                &mut files::Capture::default(),
            );
        };
        let sources = CatalogSources::read(directory, environment)?;
        Self::from_sources(&sources)
    }

    /// Project agents can narrow or disable a definition, but cannot supply
    /// a model. Resolve the shared catalog before applying those restrictions.
    pub(crate) fn global(service: &Path) -> Result<Self, AgentCatalogError> {
        let Some(environment) = CatalogEnvironment::configured(service)? else {
            return Self::base(
                Vec::new(),
                &BTreeMap::new(),
                Vec::new(),
                &mut files::Capture::default(),
            );
        };
        let roots = vec![environment.home.join(".claude").join("agents")];
        Self::from_roots(&CatalogSources::global(environment)?, roots)
    }

    pub fn from_sources(sources: &CatalogSources) -> Result<Self, AgentCatalogError> {
        Self::from_roots(sources, claude::roots(sources)?)
    }

    fn from_roots(
        sources: &CatalogSources,
        roots: Vec<PathBuf>,
    ) -> Result<Self, AgentCatalogError> {
        crate::permission_preset::validate_agent_scopes(&sources.documents)?;
        let aliases = claude::model_aliases(sources)?;
        let plugins = load_installed(sources, &aliases)?;
        let mut capture = files::Capture::default();
        let mut catalog = Self::base(roots, &aliases, plugins, &mut capture)?;
        configured::load(
            &mut configured::ConfiguredLayers {
                definitions: &mut catalog.definitions,
                roots: &mut catalog.roots,
                sources: &mut catalog.sources,
                notes: &mut catalog.notes,
            },
            sources,
            &mut capture,
        )?;
        catalog
            .invalid
            .retain(|name, _| !catalog.definitions.contains_key(name));
        catalog.roots.extend(capture.aliases);
        Ok(catalog)
    }

    pub(crate) fn from_sources_typed(
        sources: &CatalogSources,
    ) -> Result<Self, grapt_extensions::claude_plugin::CatalogError> {
        Self::from_sources(sources).map_err(|error| match error {
            AgentCatalogError::PluginCatalog(error) => error,
            AgentCatalogError::Spec(error) => error.into(),
            AgentCatalogError::Environment(error) => {
                grapt_extensions::claude_plugin::CatalogError::Configuration(error)
            }
            other => grapt_extensions::claude_plugin::CatalogError::Projection(other.to_string()),
        })
    }

    fn base(
        claude_roots: Vec<PathBuf>,
        aliases: &BTreeMap<String, String>,
        plugins: Vec<InstalledLayer>,
        capture: &mut files::Capture,
    ) -> Result<Self, AgentCatalogError> {
        let mut definitions: BTreeMap<String, Definition> = BTreeMap::new();
        let mut sources: BTreeMap<String, Source> = BTreeMap::new();
        let mut notes: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut invalid: BTreeMap<String, String> = BTreeMap::new();
        // The Claude markdown layer sits below everything: our built-ins and
        // the user's and project's own definitions always win a same-name
        // conflict, and the TUI can say which one loaded.
        for (index, root) in claude_roots.iter().enumerate() {
            let mut layer = BTreeMap::new();
            for path in files::collect(
                root,
                &mut capture.entries,
                Some("md"),
                index == 0,
                &mut capture.aliases,
            )? {
                let (definition, agent_notes) =
                    match claude::read(&path, &mut capture.bytes, aliases) {
                        Ok(loaded) => loaded,
                        Err(error) => {
                            record_invalid_claude_agent(&mut invalid, &path, &error);
                            continue;
                        }
                    };
                if layer
                    .insert(definition.name.clone(), (definition, agent_notes))
                    .is_some()
                {
                    return Err(AgentCatalogError::DuplicateAgentName(root.clone()));
                }
            }
            install_layer(
                &mut definitions,
                &mut sources,
                &mut notes,
                layer,
                if index == 0 {
                    Source::ClaudeUser
                } else {
                    Source::ClaudeProject
                },
                index > 0,
            )
            .map_err(|source| AgentCatalogError::RootLayer {
                root: root.clone(),
                source,
            })?;
            if definitions.len() > MAX_AGENTS {
                return Err(AgentCatalogError::TooManyDefinitions);
            }
        }
        // Fail closed for any Claude agent name that broke in any Claude layer:
        // a broken project file must not silently fall back to an un-narrowed
        // user agent, and a broken user file must not let a project agent run
        // without the user's ceiling. Higher layers (built-ins / Grapt config)
        // may still supersede below.
        for broken in invalid.keys() {
            definitions.remove(broken);
            sources.remove(broken);
            notes.remove(broken);
        }
        let mut plugin_roots = Vec::new();
        for plugin in plugins {
            install_layer(
                &mut definitions,
                &mut sources,
                &mut notes,
                plugin.definitions,
                Source::ClaudePlugin,
                false,
            )?;
            plugin_roots.push(plugin.root);
            if definitions.len() > MAX_AGENTS {
                return Err(AgentCatalogError::TooManyDefinitions);
            }
        }
        for (name, definition) in builtins() {
            sources.insert(name.clone(), Source::Builtin);
            notes.remove(&name);
            definitions.insert(name, definition);
        }
        invalid.retain(|name, _| !definitions.contains_key(name));
        // The Claude roots are definition directories too: a file added to
        // one changes what loads, so the permission owner protects them.
        let mut all_roots = claude_roots;
        all_roots.extend(plugin_roots);
        Ok(Self {
            definitions,
            roots: all_roots,
            sources,
            notes,
            invalid,
        })
    }

    pub fn selected(&self, name: &str) -> Result<Option<&Definition>, AgentSelectionRefusal> {
        if composed_agent_ids().any(|id| id == name) {
            return Ok(None);
        }
        match self.definitions.get(name) {
            Some(agent) if agent.disabled => Err(AgentSelectionRefusal::Disabled(name.to_owned())),
            Some(agent) => Ok(Some(agent)),
            None => match self.invalid.get(name) {
                Some(reason) => Err(AgentSelectionRefusal::Invalid {
                    name: name.to_owned(),
                    reason: reason.clone(),
                }),
                None => Err(AgentSelectionRefusal::Unknown(name.to_owned())),
            },
        }
    }

    pub fn selected_for(
        &self,
        name: &str,
        child: bool,
    ) -> Result<Option<&Definition>, AgentSelectionRefusal> {
        let definition = self.selected(name)?;
        if definition.is_some_and(|definition| !definition.mode.permits(child)) {
            return Err(AgentSelectionRefusal::ModeUnavailable {
                name: name.to_owned(),
                child,
            });
        }
        Ok(definition)
    }

    pub fn guidance(&self, selected: &str) -> Result<String, AgentSelectionRefusal> {
        let chosen = self.selected(selected)?;
        let mut text = if chosen.is_some_and(|agent| agent.mode == Mode::Primary) {
            "Named agents for spawn_agent.agent_type (this agent is primary-only; select a listed subagent explicitly):\n".to_owned()
        } else {
            "Named agents for spawn_agent.agent_type (omitting it inherits this agent):\n"
                .to_owned()
        };
        for agent in self
            .definitions
            .values()
            .filter(|agent| !agent.disabled && agent.mode != Mode::Primary && !agent.hidden)
        {
            text.push_str(&format!("- {}: {}\n", agent.name, agent.description.trim()));
        }
        if let Some(agent) = chosen {
            text.push_str(&format!(
                "\nSelected agent: {}\n{}",
                agent.name, agent.developer_instructions
            ));
        }
        Ok(text)
    }

    pub fn inventory(&self) -> Result<Vec<Value>, AgentSpecError> {
        self.definitions
            .iter()
            .filter(|(_, agent)| !agent.disabled)
            .map(|(name, agent)| {
                let source = self
                    .sources
                    .get(name)
                    .map(|source| source.spell())
                    .unwrap_or("builtin");
                // The report rides the visible roster row: once per load, in
                // the pane the user actually reads, without polluting the
                // prompt the selected agent receives.
                let description = bounded_row_text(
                    &agent.description,
                    self.notes.get(name).map(|list| list.as_slice()),
                );
                let mut value = json!({
                    "id":agent.name,"name":agent.name,"description":description,
                    "system":agent.developer_instructions,
                    "request":{"settings":{},"headers":{},"body":{}},
                    "mode":agent.mode.spell(),
                    "hidden":agent.hidden,"permissions":[],
                    "source":source,
                });
                if let Some(model) = agent.model()? {
                    value["model"] = model;
                }
                if let Some(color) = &agent.color {
                    value["color"] = json!(color);
                }
                if let Some(steps) = agent.steps {
                    value["steps"] = json!(steps.get());
                }
                Ok(value)
            })
            .collect()
    }
}

/// Report one unreadable Claude agent file against its own name, so the rest
/// of the catalog, and every prompt that does not select it, still loads.
fn record_invalid_claude_agent(
    invalid: &mut BTreeMap<String, String>,
    path: &Path,
    error: &AgentSpecError,
) {
    let key = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| path.display().to_string());
    // The refusal names the file a user must edit, whether or not the
    // underlying error already carries it.
    let shown = path.display().to_string();
    let detail = error.to_string();
    let detail = if detail.contains(&shown) {
        detail
    } else {
        format!("{shown}: {detail}")
    };
    grapt_extensions::server_log::warn(format_args!("skipping invalid agent definition {detail}"));
    invalid.insert(key, detail);
}

fn builtins() -> BTreeMap<String, Definition> {
    let read_tools = read_tools();
    [
        ("default", "General purpose assistant.", "Carry out the assigned task.", None),
        ("build", "Implement and verify changes.", "Implement the requested changes and run appropriate checks.", None),
        (PLAN_AGENT, "Inspect the repository and prepare a plan.", "Inspect the relevant code, clarify material ambiguities and prepare an actionable plan. Do not change project files; write plan documents only under plans/. Use the offered file-editing tool to create the first plan and its parent directories.", Some(planning_tools())),
        ("worker", "Implement a focused task.", "Complete the assigned work; preserve unrelated edits by other workers.", None),
        ("explorer", "Read and explain the codebase.", "Explore the relevant code and report concise findings with file references. Do not modify files.", Some(read_tools.clone())),
        ("reviewer", "Review correctness and maintainability.", "Review the assigned changes. Report concrete defects with file references and explain their consequences. Do not modify files.", Some(read_tools)),
    ].into_iter().map(|(name, description, prompt, tools)| (name.into(), Definition {
        name:name.into(), description:description.into(), developer_instructions:prompt.into(), model:None, tools, color:None,
        mode: match name { "default" => Mode::All, "build" | PLAN_AGENT => Mode::Primary, _ => Mode::Subagent }, steps:None, disabled:false, hidden:false,
    })).collect()
}

fn read_tools() -> BTreeSet<String> {
    BTreeSet::from_iter(
        [
            "read",
            "read_lines",
            "glob",
            "grep",
            "list",
            "web_fetch",
            "websearch",
            "read_history",
            "memory",
            "view_image",
            "read_pdf",
            "read_notebook",
            "skill",
            "update_plan",
        ]
        .map(str::to_owned),
    )
}

pub(super) fn planning_tools() -> BTreeSet<String> {
    let mut tools = read_tools();
    tools.extend(
        [
            "write",
            "edit",
            "apply_patch",
            "patch",
            "request_user_input",
        ]
        .map(str::to_owned),
    );
    tools
}

/// Resolve the effective permission policy for `record` and its ancestors,
/// applying each layer's specialist tool restrictions and definition roots.
pub(crate) fn effective_policy(
    service_root: &Path,
    record: &grapt_session::SessionRecord,
    parent_record: impl FnMut(
        &grapt_types::SessionId,
    ) -> Result<
        grapt_session::SessionRecord,
        crate::permission_preset::EffectivePolicyError,
    >,
) -> Result<crate::permission_preset::ResolvedPolicy, crate::permission_preset::EffectivePolicyError>
{
    let sources = crate::permission_preset::discover(service_root, record)?;
    effective_policy_in(service_root, &sources, record, parent_record)
}

/// [`effective_policy`] judged on `sources`, the snapshot of the configuration
/// at `record`'s directory its caller already took.
pub(crate) fn effective_policy_in(
    service_root: &Path,
    sources: &CatalogSources,
    record: &grapt_session::SessionRecord,
    parent_record: impl FnMut(
        &grapt_types::SessionId,
    ) -> Result<
        grapt_session::SessionRecord,
        crate::permission_preset::EffectivePolicyError,
    >,
) -> Result<crate::permission_preset::ResolvedPolicy, crate::permission_preset::EffectivePolicyError>
{
    crate::permission_preset::effective_with_agent(
        service_root,
        sources,
        record,
        parent_record,
        |sources, selected_agent| {
            let agents = Catalog::from_sources(sources).map_err(|error| {
                crate::permission_preset::EffectivePolicyError::Configuration(error.to_string())
            })?;
            let tools = agents
                .selected(selected_agent)
                .map_err(|error| {
                    crate::permission_preset::EffectivePolicyError::Configuration(error.to_string())
                })?
                .and_then(|agent| agent.tools.clone());
            let plan_tools = (selected_agent == PLAN_AGENT).then(planning_tools);
            Ok(crate::permission_preset::AgentPolicy {
                tools,
                roots: agents.roots,
                plan_tools,
            })
        },
    )
}
