//! Ordered user rules and repository narrowing over existing permission inputs.
use super::*;
use grapt_config::ConfigValue;
use grapt_extensions::CatalogDocument;

const MAX_PATTERN_BYTES: usize = 4096;

/// One source's ordinary and argv rules share its authority and ordering.
#[derive(Debug, Clone)]
pub(super) struct ConfiguredLayer {
    ordinary: Layer,
    execution: Vec<execution::PrefixRule>,
    planning_root: Option<String>,
}

impl ConfiguredLayer {
    pub(super) fn planning(root: String) -> Self {
        Self {
            ordinary: Layer {
                name: LayerName::Config,
                rules: vec![
                    Rule::new("edit", "*", Effect::Deny),
                    Rule::new("memory.write", "*", Effect::Deny),
                ],
                floor: true,
                compose: Compose::Narrow,
            },
            execution: Vec::new(),
            planning_root: Some(root),
        }
    }

    pub(super) fn read_only_memory() -> Self {
        Self {
            ordinary: Layer {
                name: LayerName::Config,
                rules: vec![Rule::new("memory.write", "*", Effect::Deny)],
                floor: true,
                compose: Compose::Narrow,
            },
            execution: Vec::new(),
            planning_root: None,
        }
    }

    pub(super) fn planning_root(&self) -> Option<&str> {
        self.planning_root.as_deref()
    }

    pub(super) fn rule_count(&self) -> usize {
        self.ordinary.rules.len() + self.execution.len()
    }

    pub(super) fn materialize(&self, checks: &execution::Checks<'_>) -> Vec<Layer> {
        let mut ordinary = self.ordinary.clone();
        if let Some(root) = &self.planning_root {
            ordinary.rules.extend(checks.planning_rules(root));
        }
        let mut layers = vec![ordinary];
        let rules = checks.rules(&self.execution);
        if !rules.is_empty() {
            layers.push(Layer {
                name: self.ordinary.name,
                rules,
                floor: self.ordinary.floor,
                compose: self.ordinary.compose,
            });
        }
        layers
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PermissionRuleCause {
    #[error("agent must be an object; define roles under agents")]
    LegacyAgentNotObject,
    #[error("agent entries must be objects")]
    AgentEntryNotObject,
    #[error("agent accepts only permission and execpolicy; define roles under agents")]
    InvalidAgentField,
    #[error("agent configuration must be an object")]
    AgentConfigNotObject,
    #[error("selected agent configuration must be an object")]
    SelectedAgentNotObject,
    #[error("permission configuration exceeds 1024 rules")]
    TooManyRules,
    #[error("permission pattern must contain 1..4096 bytes")]
    InvalidPatternLength,
    #[error("permission must be an effect or an action object")]
    InvalidPermissionValue,
    #[error("{0}")]
    Effect(#[from] super::PermissionEffectError),
    #[error("{0}")]
    Execution(#[from] execution::ExecutionRuleError),
}

#[derive(Debug, thiserror::Error)]
#[error("{}", grapt_extensions::refusal_text(&cause.to_string(), Path::new(source)))]
pub(crate) struct PermissionConfigError {
    pub(crate) source: String,
    #[source]
    pub(crate) cause: PermissionRuleCause,
}

impl PermissionConfigError {
    fn document(document: &CatalogDocument, cause: PermissionRuleCause) -> Self {
        Self {
            source: document.source.clone(),
            cause,
        }
    }
}

/// The singular key configures authority rules, never role definitions.
pub(crate) fn validate_agent_scopes(
    documents: &[CatalogDocument],
) -> Result<(), PermissionConfigError> {
    for document in documents {
        let Some(legacy) = document.value.get("agent") else {
            continue;
        };
        let entries = legacy.value().as_object().ok_or_else(|| {
            PermissionConfigError::document(document, PermissionRuleCause::LegacyAgentNotObject)
        })?;
        for (_, entry) in entries {
            let fields = entry.value().as_object().ok_or_else(|| {
                PermissionConfigError::document(document, PermissionRuleCause::AgentEntryNotObject)
            })?;
            if fields
                .iter()
                .any(|(name, _)| !matches!(name.value().as_str(), "permission" | "execpolicy"))
            {
                return Err(PermissionConfigError::document(
                    document,
                    PermissionRuleCause::InvalidAgentField,
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn layers(
    documents: &[CatalogDocument],
    agent: &str,
) -> Result<Vec<ConfiguredLayer>, PermissionConfigError> {
    validate_agent_scopes(documents)?;
    let mut layers = Vec::new();
    let mut total = 0;
    for document in documents {
        let mut rules = Vec::new();
        let mut execution = Vec::new();
        let mut parse_scope = |scope: &ConfigValue| -> Result<(), PermissionRuleCause> {
            if let Some(permission) = scope.get("permission") {
                parse(permission.value(), &mut rules)?;
            }
            if let Some(value) = scope.get("execpolicy") {
                execution::parse(value.value(), &mut execution)?;
            }
            Ok(())
        };
        parse_scope(&document.value)
            .map_err(|cause| PermissionConfigError::document(document, cause))?;
        if let Some(agents) = document.value.get("agent") {
            let agents = agents.value();
            if agents.as_object().is_none() {
                return Err(PermissionConfigError::document(
                    document,
                    PermissionRuleCause::AgentConfigNotObject,
                ));
            }
            if let Some(selected) = agents.get(agent) {
                if selected.value().as_object().is_none() {
                    return Err(PermissionConfigError::document(
                        document,
                        PermissionRuleCause::SelectedAgentNotObject,
                    ));
                }
                parse_scope(selected.value())
                    .map_err(|cause| PermissionConfigError::document(document, cause))?;
            }
        }
        total += rules.len() + execution.len();
        if total > MAX_RULES {
            return Err(PermissionConfigError::document(
                document,
                PermissionRuleCause::TooManyRules,
            ));
        }
        if !rules.is_empty() || !execution.is_empty() {
            layers.push(ConfiguredLayer {
                planning_root: None,
                ordinary: Layer {
                    name: LayerName::Config,
                    rules,
                    floor: !user_owned(document.origin),
                    compose: if user_owned(document.origin) {
                        Compose::Override
                    } else {
                        Compose::Narrow
                    },
                },
                execution,
            });
        }
    }
    Ok(layers)
}

fn push(
    rules: &mut Vec<Rule>,
    action: &str,
    resource: &str,
    value: &ConfigValue,
) -> Result<(), PermissionRuleCause> {
    if action.is_empty()
        || resource.is_empty()
        || action.len() > MAX_PATTERN_BYTES
        || resource.len() > MAX_PATTERN_BYTES
    {
        return Err(PermissionRuleCause::InvalidPatternLength);
    }
    if rules.len() >= MAX_RULES {
        return Err(PermissionRuleCause::TooManyRules);
    }
    let action = match action {
        "bash" => "shell",
        "web_fetch" => "webfetch",
        "view_image" => "read",
        action => action,
    };
    rules.push(Rule::new(action, resource, effect(value)?));
    Ok(())
}

fn parse(value: &ConfigValue, rules: &mut Vec<Rule>) -> Result<(), PermissionRuleCause> {
    if value.as_str().is_some() {
        return push(rules, "*", "*", value);
    }
    let actions = value
        .as_object()
        .ok_or(PermissionRuleCause::InvalidPermissionValue)?;
    for (action, value) in actions {
        let action = action.value().as_str();
        if let Some(resources) = value.value().as_object() {
            for (resource, effect) in resources {
                push(rules, action, resource.value().as_str(), effect.value())?;
            }
        } else {
            push(rules, action, "*", value.value())?;
        }
    }
    Ok(())
}
