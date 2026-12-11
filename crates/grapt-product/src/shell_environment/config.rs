//! Shell environment policy read from configuration documents, by authority.
//! Only a document the user wrote for themselves can set values or widen what a
//! command inherits; a repository document can only remove names. The two are
//! separate types, so repository values cannot reach a command's environment.
use super::EnvironmentError;
use super::{core_name, insert, secret_name, CatalogDocument, ConfigValue, Inherit, Policy};
use crate::dogfood::catalog_config::user_owned;

const MAX_PATTERNS: usize = 64;
const MAX_PATTERN_BYTES: usize = 256;
const MAX_SET: usize = 64;

/// Documents the user wrote for themselves.
pub(super) struct UserOwnedConfig<'a>(Vec<&'a CatalogDocument>);

/// Documents a repository supplies.
pub(super) struct RepoConfig<'a>(Vec<&'a CatalogDocument>);

/// Split `documents` by who wrote them.
pub(super) fn split(documents: &[CatalogDocument]) -> (UserOwnedConfig<'_>, RepoConfig<'_>) {
    let (user, repo) = documents
        .iter()
        .partition(|document| user_owned(document.origin));
    (UserOwnedConfig(user), RepoConfig(repo))
}

/// What one repository document may do to an environment: remove names, never
/// add, set or restore them.
pub(super) struct Narrowing {
    inherit: Inherit,
    exclude: Vec<regex::Regex>,
    include_only: Vec<regex::Regex>,
    credentials: Vec<String>,
}

impl Narrowing {
    /// One narrowing per repository document, in fold order. A document that
    /// sets a value is refused with `refusal`, naming the document.
    pub(super) fn from_repo(
        config: &RepoConfig<'_>,
        refusal: &str,
    ) -> Result<Vec<Self>, EnvironmentError> {
        config
            .0
            .iter()
            .map(|document| {
                let Policy {
                    inherit,
                    exclude,
                    include_only,
                    set,
                    credentials,
                } = Policy::fold([&document.value])?;
                if !set.is_empty() {
                    return Err(EnvironmentError::RepositoryAssignment(
                        document.refusal(refusal),
                    ));
                }
                Ok(Self {
                    inherit,
                    exclude,
                    include_only,
                    credentials,
                })
            })
            .collect()
    }

    /// Whether `name` survives this document's filters.
    pub(super) fn retains(&self, name: &str, windows: bool) -> bool {
        !secret_name(name, &self.credentials)
            && !matches!(self.inherit, Inherit::None)
            && (!matches!(self.inherit, Inherit::Core) || core_name(name, windows))
            && !self.exclude.iter().any(|pattern| pattern.is_match(name))
            && (self.include_only.is_empty()
                || self
                    .include_only
                    .iter()
                    .any(|pattern| pattern.is_match(name)))
    }
}

impl Policy {
    /// The policy the user's own documents declare, values included.
    pub(super) fn from_user(config: &UserOwnedConfig<'_>) -> Result<Self, EnvironmentError> {
        Self::fold(config.0.iter().map(|document| &document.value))
    }

    #[cfg(test)]
    pub(super) fn from_user_values<'a>(
        documents: impl IntoIterator<Item = &'a ConfigValue>,
    ) -> Result<Self, EnvironmentError> {
        Self::fold(documents)
    }

    fn fold<'a>(
        documents: impl IntoIterator<Item = &'a ConfigValue>,
    ) -> Result<Self, EnvironmentError> {
        let mut policy = Self::default();
        for document in documents {
            if let Some(name) = document
                .get("provider")
                .and_then(|p| p.value().get("credential"))
                .and_then(|c| c.value().as_str())
                .and_then(|s| s.strip_prefix("env:"))
            {
                policy.credentials.push(name.to_owned());
            }
            let Some(value) = document.get("shell_environment_policy") else {
                continue;
            };
            let fields = value
                .value()
                .as_object()
                .ok_or(EnvironmentError::PolicyNotObject)?;
            for (key, value) in fields {
                match key.value().as_str() {
                    "inherit" => {
                        policy.inherit = match value.value().as_str() {
                            Some("all") => Inherit::All,
                            Some("core") => Inherit::Core,
                            Some("none") => Inherit::None,
                            _ => return Err(EnvironmentError::InvalidInheritance),
                        }
                    }
                    "exclude" => policy.exclude = patterns(value.value(), "exclude")?,
                    "include_only" => {
                        policy.include_only = patterns(value.value(), "include_only")?
                    }
                    "set" => {
                        let pairs = value
                            .value()
                            .as_object()
                            .ok_or(EnvironmentError::SetNotObject)?;
                        if pairs.len() > MAX_SET {
                            return Err(EnvironmentError::SetBudget);
                        }
                        for (name, value) in pairs {
                            let value = value
                                .value()
                                .as_str()
                                .ok_or(EnvironmentError::NonStringSetValue)?;
                            // Configuration overrides names case-insensitively on
                            // Windows, just as the actual process environment does.
                            insert(
                                &mut policy.set,
                                name.value().as_str().into(),
                                value.into(),
                                cfg!(windows),
                            )?;
                        }
                        if policy.set.len() > MAX_SET {
                            return Err(EnvironmentError::SetBudget);
                        }
                    }
                    _ => return Err(EnvironmentError::UnknownPolicyField),
                }
            }
        }
        Ok(policy)
    }
}

fn patterns(
    value: &ConfigValue,
    field: &'static str,
) -> Result<Vec<regex::Regex>, EnvironmentError> {
    let entries = value
        .as_array()
        .ok_or(EnvironmentError::PatternListNotArray(field))?;
    if entries.len() > MAX_PATTERNS {
        return Err(EnvironmentError::PatternBudget);
    }
    entries
        .iter()
        .map(|entry| {
            let text = entry
                .value()
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= MAX_PATTERN_BYTES && !s.contains('\0'))
                .ok_or(EnvironmentError::InvalidGlob)?;
            let source = regex::escape(text).replace(r"\*", ".*").replace(r"\?", ".");
            regex::RegexBuilder::new(&format!("\\A{source}\\z"))
                .case_insensitive(true)
                .dot_matches_new_line(true)
                .build()
                .map_err(EnvironmentError::GlobCompilation)
        })
        .collect()
}
