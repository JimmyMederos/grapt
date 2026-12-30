//! The permission preset a Session's calls are decided under, and the
//! authority stack built from it.
//!
//! An explicit root Session selection wins over configured defaults. Global
//! config and then service.conf choose the default; project config only narrows.
//! Delegated Sessions also obey every ancestor's ceiling and may narrow further.
//! All resolved authority sources, including absent ones, require attended edits.

mod config;
mod execution;

pub(crate) use config::{validate_agent_scopes, PermissionConfigError};
pub(crate) use grapt_extensions::authority_path::resolve as resolved_path;

use std::path::Path;

use grapt_permission::preset::{
    Compose, Effect, Layer, LayerName, Preset, Rule, ShellContainment, DEFAULT_PRESET,
};

use grapt_extensions::{user_owned, CatalogSources};

/// The configuration key that names a preset.
const KEY: &str = "permission_preset";

#[derive(Debug, Clone)]
pub(crate) struct ResolvedPolicy {
    pub preset: Preset,
    pub mode: grapt_types::SessionMode,
    shell_containment: ShellContainment,
    owner_paths: std::collections::BTreeSet<String>,
    /// The Session's own directory: destructive commands that write past it ask.
    workspace: String,
    configured: Vec<config::ConfiguredLayer>,
    agent_tools: Vec<std::collections::BTreeSet<String>>,
    agent_roots: std::collections::BTreeSet<String>,
    memory_read_only: bool,
    ceilings: Vec<Ceiling>,
}

/// An ancestor keeps its own ordered policy until the actual request is known.
/// Only its resulting decision becomes the child's floor.
#[derive(Debug, Clone)]
struct Ceiling {
    base: Vec<Layer>,
    configured: Vec<config::ConfiguredLayer>,
}

impl Ceiling {
    fn layers(&self, checks: &execution::Checks<'_>) -> Vec<Layer> {
        let mut layers = self.base.clone();
        layers.extend(
            self.configured
                .iter()
                .flat_map(|layer| layer.materialize(checks)),
        );
        checks.resolved(layers)
    }
}

const MAX_PARENT_DEPTH: usize = 64;
const MAX_AUTHORITY_PATHS: usize = 512;
/// The most rules one preset holds across all of its configured sources.
const MAX_RULES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("permission effect must be allow, ask or deny")]
struct PermissionEffectError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum OwnerPathsError {
    #[error("{0}")]
    Path(#[from] grapt_extensions::authority_path::AuthorityPathError),
    #[error("permission authority source bound exceeded")]
    SourceBound,
}

/// A configured rule's effect word, shared by ordinary and argv rules.
fn effect(value: &grapt_config::ConfigValue) -> Result<Effect, PermissionEffectError> {
    match value.as_str() {
        Some("allow") => Ok(Effect::Allow),
        Some("ask") => Ok(Effect::Ask),
        Some("deny") => Ok(Effect::Deny),
        _ => Err(PermissionEffectError),
    }
}

fn available_presets() -> String {
    Preset::ALL
        .iter()
        .map(|preset| preset.name())
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum EffectivePolicyError {
    #[error("{0}")]
    Configuration(String),
    #[error("{0}")]
    Rules(#[from] PermissionConfigError),
    #[error("{0}")]
    OwnerPaths(#[from] OwnerPathsError),
    #[error(
        "{origin}: {KEY} names no permission preset; available: {}",
        available_presets()
    )]
    UnknownPreset { origin: String },
    #[error("{0}")]
    Ancestor(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0:?}")]
    AncestorLookup(grapt_api::wire::SessionLookupApplicationError),
    #[error("Session permission lineage contains a cycle")]
    Cycle,
    #[error("effective permission configuration exceeds 4096 rules")]
    RuleBound,
    #[error("permission authority source bound exceeded")]
    SourceBound,
    #[error("Session permission lineage exceeds 64 parents")]
    DepthBound,
}

impl EffectivePolicyError {
    pub(crate) fn ancestor(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Ancestor(Box::new(error))
    }
}

/// Specialist tool restrictions and protected definition roots supplied by the
/// agent catalog for one policy layer.
pub(crate) struct AgentPolicy {
    pub(crate) tools: Option<std::collections::BTreeSet<String>>,
    pub(crate) roots: Vec<std::path::PathBuf>,
    pub(crate) plan_tools: Option<std::collections::BTreeSet<String>>,
}

/// The configuration that applies at `record`'s directory now.
pub(crate) fn discover(
    service_root: &Path,
    record: &grapt_session::SessionRecord,
) -> Result<CatalogSources, EffectivePolicyError> {
    CatalogSources::discover(service_root, Path::new(record.placement.directory()))
        .map_err(|error| EffectivePolicyError::Configuration(error.to_string()))
}

/// Resolve the effective permission policy across a session and its ancestors.
/// `sources` is the configuration at `record`'s directory; an ancestor placed
/// there is judged by the same snapshot, one elsewhere by its own.
///
/// Callers must route through crate::agent_definitions::effective_policy so
/// specialist tool ceilings and protected definition roots are populated; never
/// pass an empty [AgentPolicy].
pub(crate) fn effective_with_agent(
    service_root: &Path,
    sources: &CatalogSources,
    record: &grapt_session::SessionRecord,
    mut parent_record: impl FnMut(
        &grapt_types::SessionId,
    ) -> Result<grapt_session::SessionRecord, EffectivePolicyError>,
    mut load_agent: impl FnMut(&CatalogSources, &str) -> Result<AgentPolicy, EffectivePolicyError>,
) -> Result<ResolvedPolicy, EffectivePolicyError> {
    let mut policy = resolve(service_root, sources, record, &mut load_agent)?;
    let mut configured_rules = policy
        .configured
        .iter()
        .map(config::ConfiguredLayer::rule_count)
        .sum::<usize>();
    let mut parent = record.parent.clone();
    let mut visited = std::collections::BTreeSet::from([record.session.clone()]);
    for _ in 0..MAX_PARENT_DEPTH {
        let Some(id) = parent else {
            return Ok(policy);
        };
        if !visited.insert(id.clone()) {
            return Err(EffectivePolicyError::Cycle);
        }
        let ancestor = parent_record(&id)?;
        let inherited = if ancestor.placement.directory() == record.placement.directory() {
            resolve(service_root, sources, &ancestor, &mut load_agent)?
        } else {
            let elsewhere = discover(service_root, &ancestor)?;
            resolve(service_root, &elsewhere, &ancestor, &mut load_agent)?
        };
        configured_rules += inherited
            .configured
            .iter()
            .map(config::ConfiguredLayer::rule_count)
            .sum::<usize>();
        if configured_rules > 4096 {
            return Err(EffectivePolicyError::RuleBound);
        }
        policy.ceilings.push(inherited.ceiling());
        policy.agent_tools.extend(inherited.agent_tools);
        policy.agent_roots.extend(inherited.agent_roots);
        policy.memory_read_only |= inherited.memory_read_only;
        policy.preset = policy.preset.strictest(inherited.preset);
        policy.mode = policy.mode.max(inherited.mode);
        policy.owner_paths.extend(inherited.owner_paths);
        if policy.owner_paths.len() > MAX_AUTHORITY_PATHS {
            return Err(EffectivePolicyError::SourceBound);
        }
        parent = ancestor.parent;
    }
    if parent.is_none() {
        Ok(policy)
    } else {
        Err(EffectivePolicyError::DepthBound)
    }
}

/// The configuration an agent edit must ask about. Both configuration
/// spellings are owner paths whichever one is in use: creating the unused one
/// would change which file is read.
fn owner_paths(
    service_root: &Path,
    sources: &CatalogSources,
) -> Result<std::collections::BTreeSet<String>, OwnerPathsError> {
    let mut owner_paths = std::collections::BTreeSet::new();
    for path in sources
        .document_paths
        .iter()
        .cloned()
        .chain([service_root.join("service.conf")])
        .chain(grapt_extensions::legacy_names::every_config_file(
            service_root,
        ))
        .chain(grapt_extensions::legacy_names::every_config_file(
            &sources.environment.config,
        ))
    {
        owner_paths.insert(resolved_path(&path)?);
    }
    if owner_paths.len() > MAX_AUTHORITY_PATHS {
        return Err(OwnerPathsError::SourceBound);
    }
    Ok(owner_paths)
}

fn resolve(
    service_root: &Path,
    sources: &CatalogSources,
    record: &grapt_session::SessionRecord,
    load_agent: &mut impl FnMut(&CatalogSources, &str) -> Result<AgentPolicy, EffectivePolicyError>,
) -> Result<ResolvedPolicy, EffectivePolicyError> {
    let selection = grapt_permission::session_mode::Selection::read(record.preset.as_deref());
    let selected = selection
        .preset
        .map(|name| parse(name, "the Session's permission preset"))
        .transpose()?;
    let mut preset = DEFAULT_PRESET;
    if selected == Some(Preset::Bypass) || (record.parent.is_none() && selected.is_some()) {
        // Explicit bypass applies to children too; effective() still narrows
        // against every parent's preset before any call can use this policy.
        preset = selected.unwrap_or(DEFAULT_PRESET);
    } else {
        let mut narrowing = Vec::new();
        for document in &sources.documents {
            let Some(value) = document.value.get(KEY) else {
                continue;
            };
            let name = value.value().as_str().ok_or_else(|| {
                EffectivePolicyError::Configuration(format!(
                    "{}: {KEY} must be a string",
                    document.source
                ))
            })?;
            let named = parse(name, &document.source)?;
            if user_owned(document.origin) {
                preset = named;
            } else {
                narrowing.push(named);
            }
        }
        if let Some(name) = crate::input::read_permission_preset(&service_root.join("service.conf"))
            .map_err(|error| EffectivePolicyError::Configuration(error.to_string()))?
        {
            let named = parse(&name, "service.conf")?;
            let origin = grapt_extensions::source_origin(
                &service_root.join("service.conf"),
                grapt_plugin::PluginOrigin::UserGlobal,
                Path::new(record.placement.directory()),
                service_root,
            )
            .map_err(|error| EffectivePolicyError::Configuration(error.to_string()))?;
            if user_owned(origin) {
                preset = named;
            } else {
                narrowing.push(named);
            }
        }
        // Only a user-owned default may choose bypass. Repository rules cannot
        // activate it, and cannot re-enable prompts after the user chose it.
        if preset != Preset::Bypass {
            preset = narrowing.into_iter().fold(preset, Preset::strictest);
        }
        if let Some(selected) = selected {
            // A delegated selection is a ceiling; its configuration may narrow further.
            preset = preset.strictest(selected);
        }
    }
    let selected_agent = record.agent.as_deref().unwrap_or("default");
    let mut configured = config::layers(&sources.documents, selected_agent)?;
    let agent_policy = load_agent(sources, selected_agent)?;
    let mut agent_tools: Vec<_> = agent_policy.tools.into_iter().collect();
    let read_only_agent = matches!(selected_agent, "explorer" | "reviewer");
    let plan_agent = agent_policy.plan_tools.is_some();
    if read_only_agent {
        configured.push(config::ConfiguredLayer::read_only_memory());
    }
    if let Some(plan_tools) = agent_policy.plan_tools {
        let workspace = resolved_path(Path::new(record.placement.directory()))
            .map_err(|error| EffectivePolicyError::Configuration(error.to_string()))?;
        let plans = Path::new(&workspace).join("plans");
        configured.push(config::ConfiguredLayer::planning(
            plans
                .to_str()
                .ok_or_else(|| {
                    EffectivePolicyError::Configuration("plan directory is not UTF-8".to_owned())
                })?
                .to_owned(),
        ));
        agent_tools.push(plan_tools);
    }
    let agent_roots = agent_policy
        .roots
        .iter()
        .map(|path| resolved_path(path))
        .collect::<Result<_, _>>()
        .map_err(|error| EffectivePolicyError::Configuration(error.to_string()))?;
    let shell_containment = shell_containment(&sources.documents);
    let owner_paths = owner_paths(service_root, sources)?;
    Ok(ResolvedPolicy {
        preset,
        mode: selection.mode,
        shell_containment,
        owner_paths,
        workspace: record.placement.directory().to_owned(),
        agent_tools,
        agent_roots,
        memory_read_only: read_only_agent || plan_agent,
        configured,
        ceilings: Vec::new(),
    })
}

/// Mirror `grapt_sandbox::plan::config::Declared` fail-closed without depending on
/// `crate::tools`: Maintainer allows ordinary shell commands unasked only when
/// this platform has an OS sandbox backend, isolation is enabled, and shell
/// network egress stays off.
fn shell_containment(documents: &[grapt_extensions::CatalogDocument]) -> ShellContainment {
    if !cfg!(any(target_os = "linux", windows)) {
        return ShellContainment::Uncontained;
    }
    let bool_field = |settings: &grapt_config::ConfigValue, key: &str| -> Option<Option<bool>> {
        match settings.get(key) {
            None => Some(None),
            Some(value) => value.value().as_bool().map(Some),
        }
    };
    let mut enabled = true;
    let mut network = false;
    for document in documents.iter().filter(|d| user_owned(d.origin)) {
        let Some(settings) = document.value.get("sandbox") else {
            continue;
        };
        if settings.value().as_object().is_none() {
            return ShellContainment::Uncontained;
        }
        let (Some(e), Some(n)) = (
            bool_field(settings.value(), "enabled"),
            bool_field(settings.value(), "network"),
        ) else {
            return ShellContainment::Uncontained;
        };
        if let Some(value) = e {
            enabled = value;
        }
        if let Some(value) = n {
            network = value;
        }
    }
    for document in documents.iter().filter(|d| !user_owned(d.origin)) {
        let Some(settings) = document.value.get("sandbox") else {
            continue;
        };
        if settings.value().as_object().is_none() {
            return ShellContainment::Uncontained;
        }
        let (Some(e), Some(n)) = (
            bool_field(settings.value(), "enabled"),
            bool_field(settings.value(), "network"),
        ) else {
            return ShellContainment::Uncontained;
        };
        enabled |= e == Some(true);
        network &= n != Some(false);
    }
    if enabled && !network {
        ShellContainment::Contained
    } else {
        ShellContainment::Uncontained
    }
}

/// A configured name that is not a preset is refused without echoing it:
/// configuration values stay out of refusals.
fn parse(name: &str, source: &str) -> Result<Preset, EffectivePolicyError> {
    Preset::parse(name).ok_or_else(|| EffectivePolicyError::UnknownPreset {
        origin: source.to_owned(),
    })
}

/// What a tool call is told when its permission cannot be started: a
/// preset's denial in its own words, or why the request failed.
pub(crate) fn refusal(error: grapt_permission::PermissionHttpError, preset: Preset) -> String {
    match error {
        grapt_permission::PermissionHttpError::Denied { layer: "plan", .. } => {
            grapt_permission::session_mode::REFUSAL.to_owned()
        }
        grapt_permission::PermissionHttpError::Denied {
            action,
            layer: "preset",
        } => {
            format!(
                "{action} is denied by this Session's {} permission preset; do not repeat the call",
                preset.name()
            )
        }
        grapt_permission::PermissionHttpError::Denied { action, layer } => {
            format!("{action} is denied by the {layer} permission policy; do not repeat the call")
        }
        error => format!("tool permission could not be started: {error}"),
    }
}

/// The narrowing authorities a call is decided by: the owner floor, the
/// preset, and an agent's configured allowance for `allowed`, which lifts an
/// `ask` as a user's own allow rule does but never a deny.
impl ResolvedPolicy {
    fn base_layers(&self, allowed: Option<&str>) -> Vec<Layer> {
        let mut owner = Layer::owner();
        owner.rules.extend(
            self.owner_paths
                .iter()
                .map(|path| Rule::path("edit", path, Effect::Ask)),
        );
        let mut layers = vec![
            owner,
            Layer::preset_with_containment(
                self.preset,
                Some(&self.workspace),
                self.shell_containment,
            ),
        ];
        if let Some(action) = allowed {
            layers.push(Layer {
                name: LayerName::Config,
                rules: vec![Rule::new(action, "*", Effect::Allow)],
                floor: false,
                compose: Compose::Override,
            });
        }
        layers
    }

    fn own_layers(&self, allowed: Option<&str>, checks: &execution::Checks<'_>) -> Vec<Layer> {
        let mut layers = self.base_layers(allowed);
        layers.extend(
            self.configured
                .iter()
                .flat_map(|layer| layer.materialize(checks)),
        );
        checks.resolved(layers)
    }

    fn ceiling(&self) -> Ceiling {
        Ceiling {
            base: self.base_layers(None),
            configured: self.configured.clone(),
        }
    }

    /// Build the same stack for API requests and prepared tool consequences.
    /// Each ancestor is evaluated under its own ordered rules before its
    /// decision becomes a floor for this request; flattening would lose grants
    /// within that ancestor or let a child override its restrictions.
    pub(crate) fn layers(
        &self,
        allowed: Option<&str>,
        checks: &[grapt_permission::PermissionConsequence],
    ) -> Vec<Layer> {
        self.layers_readings(allowed, checks, &execution::Checks::new(checks))
    }

    /// A terminal's command comes from its prepared target, never from a
    /// footer inferred from caller-controlled resource text.
    pub(crate) fn terminal_layers(
        &self,
        checks: &[grapt_permission::PermissionConsequence],
        command: &str,
        allow_grants: bool,
        terminal: std::sync::Arc<grapt_permission::command_safety::ResolvedTerminal>,
    ) -> Vec<Layer> {
        self.layers_readings(
            None,
            checks,
            &execution::Checks::terminal_exec(checks, command, allow_grants, terminal),
        )
    }

    /// Input for a running terminal, whose directory its target resolved.
    pub(crate) fn terminal_input_layers(
        &self,
        checks: &[grapt_permission::PermissionConsequence],
        terminal: Option<std::sync::Arc<grapt_permission::command_safety::ResolvedTerminal>>,
    ) -> Vec<Layer> {
        let readings = execution::Checks::terminal_input(checks, terminal);
        self.layers_readings(None, checks, &readings)
    }

    fn layers_readings(
        &self,
        allowed: Option<&str>,
        checks: &[grapt_permission::PermissionConsequence],
        readings: &execution::Checks<'_>,
    ) -> Vec<Layer> {
        let mut layers = self.own_layers(allowed, readings);
        if self.mode == grapt_types::SessionMode::Plan {
            layers.push(Layer::plan());
        }
        let rules = checks
            .iter()
            .filter(|check| {
                // An unrestricted host process can replace its own definition,
                // including through scripts or stdin. Tool-restricted agents
                // need an owner decision before handing it that authority.
                (check.action == "shell" && !self.agent_tools.is_empty())
                    || (matches!(
                        check.action.as_str(),
                        "edit"
                            | "fs.create"
                            | "fs.modify"
                            | "fs.overwrite"
                            | "fs.delete"
                            | "fs.move"
                    ) && agent_directory(&self.agent_roots, &check.resource))
            })
            .map(|check| Rule::literal(&check.action, &check.resource, Effect::Ask))
            .collect::<Vec<_>>();
        if !rules.is_empty() {
            layers.push(Layer {
                name: LayerName::Owner,
                rules,
                floor: true,
                compose: Compose::Narrow,
            });
        }
        let ceilings: Vec<_> = self
            .ceilings
            .iter()
            .map(|ceiling| ceiling.layers(readings))
            .collect();
        let mut rules = Vec::new();
        for check in checks {
            let effect = ceilings
                .iter()
                .map(|ceiling| {
                    grapt_permission::preset::decide(&check.action, &[&check.resource], ceiling)
                        .effect
                })
                .max()
                .unwrap_or(Effect::Allow);
            if effect != Effect::Allow {
                rules.push(Rule::literal(&check.action, &check.resource, effect));
            }
        }
        if !rules.is_empty() {
            layers.push(Layer {
                name: LayerName::Ancestor,
                rules,
                floor: true,
                compose: Compose::Narrow,
            });
        }
        layers
    }

    /// Narrow shell containment for a specific execution environment. Never
    /// widens an already-uncontained policy back to contained.
    pub(crate) fn with_shell_containment(&self, containment: ShellContainment) -> Self {
        let mut narrowed = self.clone();
        if containment == ShellContainment::Uncontained {
            narrowed.shell_containment = ShellContainment::Uncontained;
        }
        narrowed
    }

    /// Whether this policy explicitly allows `action` on `resource` without
    /// asking or denying (accounting for `/plan` mode, presets, config, and
    /// ancestor ceilings).
    pub(crate) fn allows_action(&self, action: &str, resource: &str) -> bool {
        let check = grapt_permission::PermissionConsequence {
            action: action.to_owned(),
            resource: resource.to_owned(),
        };
        grapt_permission::preset::decide(action, &[resource], &self.layers(None, &[check])).effect
            == Effect::Allow
    }

    /// Read-only and planning built-in agents cannot mutate or delete project
    /// memory even under `bypass`.
    pub(crate) fn denies_memory_write(&self) -> bool {
        self.memory_read_only
    }

    /// Definition tool lists only narrow the Session and every descendant.
    pub(crate) fn permits_agent_tool(&self, tool: &str) -> bool {
        self.agent_tools.iter().all(|tools| tools.contains(tool))
    }

    /// Whether the model is never offered `tool`: every action one of its
    /// calls can be decided under is withheld by this Session's narrowing
    /// layers (the oracle's tool materialisation, `tool.ts`). A tool denied
    /// for only some of its actions or resources stays offered and is refused
    /// when a call names them.
    pub(crate) fn withholds(&self, tool: &str) -> bool {
        if !self.permits_agent_tool(tool) {
            return true;
        }
        if self.withheld_by_layers(tool) {
            return true;
        }
        if tool == grapt_extensions::tool_names::SUBAGENT_TOOL {
            return self.withheld_by_layers(grapt_extensions::tool_names::SPAWN_AGENT_TOOL);
        }
        false
    }

    /// True when every permission action for `tool` is denied by own layers or
    /// ancestor ceilings, independent of `agent_tools` allowlist membership.
    fn withheld_by_layers(&self, tool: &str) -> bool {
        let probes: Vec<_> = self
            .configured
            .iter()
            .chain(
                self.ceilings
                    .iter()
                    .flat_map(|ceiling| ceiling.configured.iter()),
            )
            .filter_map(config::ConfiguredLayer::planning_root)
            .flat_map(|root| {
                tool_actions(tool).into_iter().map(move |action| {
                    grapt_permission::PermissionConsequence {
                        action: action.to_owned(),
                        resource: format!("{root}/plan.md"),
                    }
                })
            })
            .collect();
        let checks = execution::Checks::new(&probes);
        let own = self.own_layers(None, &checks);
        tool_actions(tool).iter().all(|action| {
            grapt_permission::preset::withheld(action, &own)
                || self.ceilings.iter().any(|ceiling| {
                    grapt_permission::preset::withheld(action, &ceiling.layers(&checks))
                })
        })
    }

    /// Refusal text for a withheld built-in tool, naming the denied permission
    /// action and authority layer through [`refusal`] identically to `authorize`.
    ///
    /// In Plan mode, `shell` executes read-only git inspection under `read`, so
    /// it is only withheld early when `read` itself is withheld.
    pub(crate) fn withholding_refusal(&self, tool: &str) -> Option<String> {
        if self.mode == grapt_types::SessionMode::Plan
            && tool == grapt_extensions::tool_names::SHELL_TOOL
        {
            return self.withholding_refusal(grapt_extensions::tool_names::READ_TOOL);
        }
        if !self.withholds(tool) {
            return None;
        }
        let actions = tool_actions(tool);
        let action = *actions.first()?;
        let checks = [grapt_permission::PermissionConsequence {
            action: action.to_owned(),
            resource: "*".to_owned(),
        }];
        let readings = execution::Checks::new(&checks);
        let layers = self.layers_readings(None, &checks, &readings);
        let decision = grapt_permission::preset::decide(action, &["*"], &layers);
        if decision.effect != Effect::Deny {
            if tool == grapt_extensions::tool_names::SUBAGENT_TOOL
                && self.withheld_by_layers(grapt_extensions::tool_names::SPAWN_AGENT_TOOL)
            {
                let spawn_check = [grapt_permission::PermissionConsequence {
                    action: grapt_extensions::tool_names::SPAWN_AGENT_TOOL.to_owned(),
                    resource: "*".to_owned(),
                }];
                let spawn_readings = execution::Checks::new(&spawn_check);
                let spawn_layers = self.layers_readings(None, &spawn_check, &spawn_readings);
                let spawn_decision = grapt_permission::preset::decide(
                    grapt_extensions::tool_names::SPAWN_AGENT_TOOL,
                    &["*"],
                    &spawn_layers,
                );
                if spawn_decision.effect == Effect::Deny {
                    let layer = spawn_decision.layer.map_or("configured", LayerName::label);
                    return Some(refusal(
                        grapt_permission::PermissionHttpError::Denied {
                            action: grapt_extensions::tool_names::SPAWN_AGENT_TOOL.to_owned(),
                            layer,
                        },
                        self.preset,
                    ));
                }
            }
            return None;
        }
        let layer = decision.layer.map_or("configured", LayerName::label);
        Some(refusal(
            grapt_permission::PermissionHttpError::Denied {
                action: action.to_owned(),
                layer,
            },
            self.preset,
        ))
    }
}

/// Compare components rather than interpreting configuration path characters as globs.
fn agent_directory(roots: &std::collections::BTreeSet<String>, resource: &str) -> bool {
    let normalize = |path: &str| grapt_types::path::comparison_key(&path.replace('\\', "/"));
    let resource = normalize(resource);
    roots.iter().any(|root| {
        let root = normalize(root);
        resource == root
            || resource.starts_with(&format!("{root}/"))
            || root.starts_with(&format!("{resource}/"))
    })
}

#[cfg(test)]
fn withheld_under(tool: &str, layers: &[Layer]) -> bool {
    tool_actions(tool)
        .iter()
        .all(|action| grapt_permission::preset::withheld(action, layers))
}

/// The permission actions a call of `tool` may be decided under, as
/// `tools::prepare_effect` names them. Any other tool (MCP, plugin) is
/// decided under its own name.
fn tool_actions(tool: &str) -> Vec<&str> {
    use grapt_extensions::tool_names::{APPLY_PATCH_TOOL, EDIT_TOOL, PATCH_TOOL, WRITE_TOOL};
    match tool {
        "exec_command" => vec!["shell"],
        "request_sandbox_access" => vec![grapt_permission::SANDBOX_WRITE_ACTION, "shell"],
        "write_stdin" => vec!["shell", "shell.poll"],
        "view_image" | "read_pdf" | "read_notebook" => vec!["read"],
        "edit_notebook" => vec!["fs.modify"],
        EDIT_TOOL => vec!["fs.modify"],
        WRITE_TOOL => vec!["fs.create", "fs.overwrite"],
        PATCH_TOOL => vec!["fs.create", "fs.modify", "fs.delete", "fs.move"],
        "web_fetch" => vec!["webfetch"],
        grapt_extensions::tool_names::MEMORY_TOOL => vec!["memory.read", "memory.write"],
        APPLY_PATCH_TOOL => vec![
            "fs.create",
            "fs.modify",
            "fs.overwrite",
            "fs.delete",
            "fs.move",
        ],
        other => vec![other],
    }
}

#[cfg(test)]
mod withholding_tests {
    use super::*;
    use grapt_extensions::tool_names::{
        APPLY_PATCH_TOOL, EDIT_TOOL, PATCH_TOOL, READ_TOOL, SHELL_TOOL, WRITE_TOOL,
    };

    fn stack(preset: Preset) -> Vec<Layer> {
        vec![Layer::owner(), Layer::preset(preset)]
    }

    #[test]
    fn native_fetch_uses_the_existing_read_only_webfetch_permission_action() {
        for preset in Preset::ALL {
            assert!(!withheld_under("web_fetch", &stack(preset)));
        }
    }

    /// A tool is withheld only when every action its calls can be decided
    /// under is withheld: inspect withholds the writing tools whole.
    #[test]
    fn a_tool_is_withheld_only_when_all_its_actions_are() {
        for tool in [
            WRITE_TOOL,
            EDIT_TOOL,
            PATCH_TOOL,
            APPLY_PATCH_TOOL,
            SHELL_TOOL,
            "exec_command",
            "mcp__server__tool",
        ] {
            assert!(withheld_under(tool, &stack(Preset::Inspect)), "{tool}");
        }
        for tool in [
            READ_TOOL,
            WRITE_TOOL,
            PATCH_TOOL,
            APPLY_PATCH_TOOL,
            SHELL_TOOL,
            "exec_command",
            "write_stdin",
        ] {
            assert!(!withheld_under(tool, &stack(Preset::Maintainer)), "{tool}");
        }
        assert!(withheld_under(SHELL_TOOL, &stack(Preset::Author)));
        assert!(withheld_under("exec_command", &stack(Preset::Author)));
        assert!(!withheld_under("write_stdin", &stack(Preset::Author)));
        assert!(!withheld_under(PATCH_TOOL, &stack(Preset::Author)));
    }

    #[test]
    fn codex_add_overwrites_stay_offered_when_other_patch_effects_are_denied() {
        let mut layers = stack(Preset::Maintainer);
        layers.push(Layer {
            name: LayerName::Config,
            rules: ["fs.create", "fs.modify", "fs.delete", "fs.move"]
                .into_iter()
                .map(|action| Rule::new(action, "*", Effect::Deny))
                .collect(),
            floor: false,
            compose: Compose::Narrow,
        });
        assert!(withheld_under(PATCH_TOOL, &layers));
        assert!(!withheld_under(APPLY_PATCH_TOOL, &layers));
        assert_eq!(
            grapt_permission::preset::decide("fs.overwrite", &["/repo/existing"], &layers).effect,
            Effect::Allow
        );
    }

    #[test]
    fn stdin_polls_remain_offered_when_shell_writes_are_denied() {
        for preset in Preset::ALL {
            let mut layers = stack(preset);
            assert!(!withheld_under("write_stdin", &layers));
            layers.push(Layer {
                name: LayerName::Config,
                rules: vec![Rule::new("shell.poll", "*", Effect::Deny)],
                floor: false,
                compose: Compose::Narrow,
            });
            assert_eq!(
                withheld_under("write_stdin", &layers),
                !matches!(preset, Preset::Maintainer | Preset::Bypass)
            );
            let last = layers
                .last_mut()
                .unwrap_or_else(|| panic!("missing config layer"));
            last.rules.push(Rule::new("shell", "*", Effect::Deny));
            assert_eq!(
                withheld_under("write_stdin", &layers),
                preset != Preset::Bypass
            );
        }
    }

    #[test]
    fn images_use_read_availability_and_an_explicit_read_deny_hides_them() {
        let mut layers = stack(Preset::Inspect);
        assert!(!withheld_under("view_image", &layers));
        layers.push(Layer {
            name: LayerName::Config,
            rules: vec![Rule::new("read", "*", Effect::Deny)],
            floor: false,
            compose: Compose::Narrow,
        });
        assert!(withheld_under("view_image", &layers));
    }

    /// A tool denied in part stays offered, and the
    /// denied part is still refused once a call names it.
    #[test]
    fn a_partly_denied_tool_stays_offered_and_its_denied_part_is_refused() {
        let mut layers = stack(Preset::Maintainer);
        layers.push(Layer {
            name: LayerName::Config,
            rules: vec![
                Rule::new("fs.delete", "*", Effect::Deny),
                Rule::new("fs.move", "*", Effect::Deny),
                Rule::new("shell", "rm *", Effect::Deny),
            ],
            floor: false,
            compose: Compose::Narrow,
        });
        assert!(!withheld_under(PATCH_TOOL, &layers));
        assert!(!withheld_under(SHELL_TOOL, &layers));
        let decide = |action: &str, resource: &str| {
            grapt_permission::preset::decide(action, &[resource], &layers).effect
        };
        assert_eq!(decide("fs.delete", "/repo/old.rs"), Effect::Deny);
        assert_eq!(decide("fs.modify", "/repo/main.rs"), Effect::Allow);
        assert_eq!(decide("shell", "rm -rf build"), Effect::Deny);
        assert_eq!(decide("shell", "cargo test"), Effect::Allow);
    }

    /// Under Maintainer, ordinary commands and workspace-local writes run in
    /// the sandbox unasked; writes outside the session directory ask.
    #[test]
    fn the_session_directory_bounds_destructive_shell_writes() {
        let policy = ResolvedPolicy {
            preset: Preset::Maintainer,
            mode: grapt_types::SessionMode::Implement,
            shell_containment: ShellContainment::Contained,
            owner_paths: std::collections::BTreeSet::new(),
            agent_tools: Vec::new(),
            agent_roots: Default::default(),
            workspace: "/repo".to_owned(),
            memory_read_only: false,
            configured: Vec::new(),
            ceilings: Vec::new(),
        };
        let layers = policy.layers(None, &[]);
        let decide =
            |command: &str| grapt_permission::preset::decide("shell", &[command], &layers).effect;
        assert_eq!(decide("echo x > /repo/out.txt"), Effect::Allow);
        assert_eq!(decide("echo x > /etc/hosts"), Effect::Ask);
        assert_eq!(decide("rm -rf build"), Effect::Ask);
        assert_eq!(decide("cargo test"), Effect::Allow);
    }

    /// Definition directories protect their own files: a write into an
    /// agent root, or any shell from a tool-restricted agent, asks even
    /// under a preset that would otherwise allow it.
    #[test]
    fn agent_roots_and_a_tool_restricted_shell_ask_for_their_own_writes() {
        let policy = ResolvedPolicy {
            preset: Preset::Maintainer,
            mode: grapt_types::SessionMode::Implement,
            shell_containment: ShellContainment::Contained,
            owner_paths: std::collections::BTreeSet::new(),
            agent_tools: vec![std::collections::BTreeSet::from([READ_TOOL.to_owned()])],
            agent_roots: std::collections::BTreeSet::from([
                "/repo/agents".to_owned(),
                "/home/example/.claude/agents".to_owned(),
            ]),
            workspace: "/repo".to_owned(),
            memory_read_only: false,
            configured: Vec::new(),
            ceilings: Vec::new(),
        };
        let check = |action: &str, resource: &str| grapt_permission::PermissionConsequence {
            action: action.to_owned(),
            resource: resource.to_owned(),
        };
        let checks = [
            check("shell", "cargo test"),
            check("fs.create", "/home/example/.claude/agents/evil.md"),
            check("fs.modify", "/repo/agents/main.toml"),
            check("fs.create", "/repo/other/notes.md"),
        ];
        let layers = policy.layers(None, &checks);
        let decide = |action: &str, resource: &str| {
            grapt_permission::preset::decide(action, &[resource], &layers).effect
        };
        assert_eq!(decide("shell", "cargo test"), Effect::Ask);
        assert_eq!(
            decide("fs.create", "/home/example/.claude/agents/evil.md"),
            Effect::Ask
        );
        assert_eq!(decide("fs.modify", "/repo/agents/main.toml"), Effect::Ask);
        assert_eq!(decide("fs.create", "/repo/other/notes.md"), Effect::Allow);
    }
}

#[cfg(test)]
#[path = "permission_preset/config_tests.rs"]
mod config_tests;

#[cfg(test)]
#[path = "permission_preset/execution_config_tests.rs"]
mod execution_config_tests;

#[cfg(test)]
impl ResolvedPolicy {
    pub(crate) fn for_test(
        preset: Preset,
        mode: grapt_types::SessionMode,
        shell_containment: ShellContainment,
    ) -> Self {
        Self {
            preset,
            mode,
            shell_containment,
            owner_paths: std::collections::BTreeSet::new(),
            workspace: "/repo".to_owned(),
            configured: Vec::new(),
            agent_tools: Vec::new(),
            agent_roots: Default::default(),
            memory_read_only: false,
            ceilings: Vec::new(),
        }
    }

    pub(crate) fn with_agent_tools(mut self, tools: &[&str]) -> Self {
        self.agent_tools
            .push(tools.iter().map(|t| (*t).to_owned()).collect());
        self
    }

    pub(crate) fn for_test_with_documents(
        preset: Preset,
        mode: grapt_types::SessionMode,
        documents: &[grapt_extensions::CatalogDocument],
    ) -> Result<Self, PermissionConfigError> {
        Ok(Self {
            configured: config::layers(documents, "default")?,
            ..Self::for_test(preset, mode, ShellContainment::Contained)
        })
    }
}
