//! Configured exact argv rules; shell syntax is owned by command_safety.
//!
//! Matching and strictest-rule aggregation follow the bounded
//! execpolicy matcher.
//! Apache-2.0, Copyright 2025 OpenAI. Modified: existing JSON configuration,
//! existing permission effects and no grant from a partly unmatched expression.
use super::*;
use grapt_config::ConfigValue;
use grapt_permission::command_safety::ResolvedTerminal;
use grapt_permission::prefix::PrefixPattern;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(super) enum ExecutionRuleError {
    #[error("execpolicy must be a rule array")]
    NotRuleArray,
    #[error("permission configuration exceeds 1024 rules")]
    TooManyRules,
    #[error("execution rule must be an object")]
    RuleNotObject,
    #[error("execution rule accepts only pattern and decision")]
    UnknownRuleField,
    #[error("execution rule decision is absent")]
    MissingDecision,
    #[error("{0}")]
    Effect(#[from] super::PermissionEffectError),
    #[error("execution rule pattern must be an argument array")]
    PatternNotArray,
    #[error("execution prefix must contain 1..64 argument positions")]
    InvalidPositionCount,
    #[error("execution argument must be a literal or literal alternatives")]
    InvalidArgument,
    #[error("execution prefix position must contain 1..64 alternatives")]
    InvalidAlternativeCount,
    #[error("execution prefix alternative must be a literal")]
    AlternativeNotLiteral,
    #[error("{0}")]
    Prefix(&'static str),
}

#[derive(Debug, Clone)]
pub(super) struct PrefixRule {
    pattern: PrefixPattern,
    effect: Effect,
}

pub(super) fn parse(
    value: &ConfigValue,
    rules: &mut Vec<PrefixRule>,
) -> Result<(), ExecutionRuleError> {
    let entries = value.as_array().ok_or(ExecutionRuleError::NotRuleArray)?;
    if entries.len() > super::MAX_RULES.saturating_sub(rules.len()) {
        return Err(ExecutionRuleError::TooManyRules);
    }
    for entry in entries {
        let entry = entry.value();
        let fields = entry.as_object().ok_or(ExecutionRuleError::RuleNotObject)?;
        if fields
            .iter()
            .any(|(key, _)| !matches!(key.value().as_str(), "pattern" | "decision"))
        {
            return Err(ExecutionRuleError::UnknownRuleField);
        }
        let effect = super::effect(
            entry
                .get("decision")
                .ok_or(ExecutionRuleError::MissingDecision)?
                .value(),
        )?;
        let positions = entry
            .get("pattern")
            .and_then(|value| value.value().as_array())
            .ok_or(ExecutionRuleError::PatternNotArray)?;
        if positions.is_empty() || positions.len() > 64 {
            return Err(ExecutionRuleError::InvalidPositionCount);
        }
        let positions = positions
            .iter()
            .map(|position| {
                let value = position.value();
                if let Some(literal) = value.as_str() {
                    return Ok(vec![literal.to_owned()]);
                }
                let alternatives = value
                    .as_array()
                    .ok_or(ExecutionRuleError::InvalidArgument)?;
                if alternatives.is_empty() || alternatives.len() > 64 {
                    return Err(ExecutionRuleError::InvalidAlternativeCount);
                }
                alternatives
                    .iter()
                    .map(|alternative| {
                        alternative
                            .value()
                            .as_str()
                            .map(str::to_owned)
                            .ok_or(ExecutionRuleError::AlternativeNotLiteral)
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;
        rules.push(PrefixRule {
            pattern: PrefixPattern::new(positions).map_err(ExecutionRuleError::Prefix)?,
            effect,
        });
    }
    Ok(())
}

/// Deny and Ask survive any other command. Allow covers the whole expression
/// only when every parsed simple command has a matching rule. An unmatched
/// expression keeps the ordinary permission/classifier decision.
pub(super) fn decision(rules: &[PrefixRule], commands: &[Vec<String>]) -> Option<Effect> {
    let mut strictest = None;
    let mut covered = !commands.is_empty();
    for command in commands {
        let effect = rules
            .iter()
            .filter(|rule| rule.pattern.matches(command))
            .map(|rule| rule.effect)
            .max();
        covered &= effect.is_some();
        strictest = strictest.max(effect);
    }
    match strictest {
        Some(Effect::Allow) if !covered => None,
        effect => effect,
    }
}

/// Parse each shell consequence once, shared by this Session and its ancestors.
/// The classifier's lexer and wrapper walker own every argv reading.
pub(super) struct Checks<'a> {
    consequences: &'a [grapt_permission::PermissionConsequence],
    allow_grants: bool,
    /// The terminal call being decided, as its target resolved it.
    terminal: Option<Arc<ResolvedTerminal>>,
    shell: Vec<(
        &'a grapt_permission::PermissionConsequence,
        grapt_permission::command_safety::CommandReading,
    )>,
}

impl<'a> Checks<'a> {
    pub(super) fn new(checks: &'a [grapt_permission::PermissionConsequence]) -> Self {
        Self {
            consequences: checks,
            allow_grants: true,
            terminal: None,
            shell: checks
                .iter()
                .filter(|check| check.action == "shell")
                .map(|check| {
                    (
                        check,
                        grapt_permission::command_safety::simple_commands(&check.resource),
                    )
                })
                .collect(),
        }
    }

    /// Only the typed, prepared terminal target supplies this command. Its
    /// display resource still matches the final literal policy decision.
    pub(super) fn terminal_exec(
        checks: &'a [grapt_permission::PermissionConsequence],
        command: &str,
        allow_grants: bool,
        terminal: Arc<ResolvedTerminal>,
    ) -> Self {
        Self {
            consequences: checks,
            allow_grants,
            terminal: Some(terminal),
            shell: checks
                .iter()
                .filter(|check| check.action == "shell")
                .map(|check| {
                    (
                        check,
                        grapt_permission::command_safety::simple_commands(command),
                    )
                })
                .collect(),
        }
    }

    /// Input typed into a running terminal keeps every ordinary reading; only
    /// the directory it runs in is known to be a path.
    pub(super) fn terminal_input(
        checks: &'a [grapt_permission::PermissionConsequence],
        terminal: Option<Arc<ResolvedTerminal>>,
    ) -> Self {
        Self {
            terminal,
            ..Self::new(checks)
        }
    }

    /// `layers`, deciding this call by what its target resolved.
    pub(super) fn resolved(&self, layers: Vec<Layer>) -> Vec<Layer> {
        let own = |layer: Layer| layer.with_terminal(self.terminal.as_ref());
        layers.into_iter().map(own).collect()
    }

    pub(super) fn rules(&self, rules: &[PrefixRule]) -> Vec<Rule> {
        if rules.is_empty() {
            return Vec::new();
        }
        self.shell
            .iter()
            .filter_map(|(check, reading)| {
                let restrictions = decision(rules, reading.restriction_commands())
                    .filter(|effect| *effect != Effect::Allow);
                let effect = decision(rules, reading.commands()).max(restrictions)?;
                // Known restrictions survive partial input; partial input never grants.
                if effect == Effect::Allow && (!self.allow_grants || !reading.is_complete()) {
                    return None;
                }
                Some(Rule::literal(&check.action, &check.resource, effect))
            })
            .collect()
    }

    pub(super) fn planning_rules(&self, root: &str) -> Vec<Rule> {
        let root = grapt_types::path::comparison_key(&root.replace('\\', "/"));
        let unlinked = |path: &str| {
            let path = Path::new(path);
            for ancestor in path.ancestors() {
                match std::fs::symlink_metadata(ancestor) {
                    Ok(metadata) => {
                        if grapt_extensions::authority_path::linked(&metadata) {
                            return false;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return false,
                }
                if ancestor == Path::new(&root) {
                    return true;
                }
            }
            false
        };
        let document = |path: &str| {
            path.strip_prefix(&root)
                .and_then(|rest| rest.strip_prefix('/'))
                .is_some_and(|rest| {
                    unlinked(path)
                        && rest.ends_with(".md")
                        && rest
                            .split('/')
                            .all(|part| !part.is_empty() && !matches!(part, "." | ".."))
                })
        };
        // Prepared patches include directory creation with their file effects.
        // Only required parents of a new plan document share its exception.
        let mut directories = std::collections::BTreeSet::new();
        let root_prefix = format!("{root}/");
        for check in self
            .consequences
            .iter()
            .filter(|check| check.action == "fs.create")
        {
            let path = grapt_types::path::comparison_key(&check.resource.replace('\\', "/"));
            if !document(&path) {
                continue;
            }
            let mut parent = path.rsplit_once('/').map(|(parent, _)| parent);
            while let Some(path) = parent {
                if path != root && !path.starts_with(&root_prefix) {
                    break;
                }
                directories.insert(path.to_owned());
                parent = path.rsplit_once('/').map(|(parent, _)| parent);
            }
        }
        self.consequences
            .iter()
            .filter(|check| {
                matches!(
                    check.action.as_str(),
                    "edit" | "fs.create" | "fs.modify" | "fs.overwrite" | "fs.delete" | "fs.move"
                )
            })
            .map(|check| {
                let path = grapt_types::path::comparison_key(&check.resource.replace('\\', "/"));
                let writable = (document(&path)
                    && matches!(
                        check.action.as_str(),
                        "fs.create" | "fs.modify" | "fs.overwrite"
                    ))
                    || (check.action == "fs.create" && directories.contains(&path));
                Rule::literal(
                    &check.action,
                    &check.resource,
                    if writable {
                        Effect::Allow
                    } else {
                        Effect::Deny
                    },
                )
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "execution_tests.rs"]
mod tests;
