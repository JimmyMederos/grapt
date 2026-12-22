//! User-owned provider concurrency, with project configuration allowed only to narrow children.
use grapt_extensions::{user_owned, CatalogEnvironment, CatalogError, CatalogSources};
use std::num::NonZeroUsize;
use std::path::Path;

/// Root executions default to unlimited up to the runtime process drain ceiling.
const MAX_ROOTS: usize = grapt_runtime::coordinator::MAX_ACTIVE_SESSION_DRAINS;
/// Child executions default to three per provider account.
const DEFAULT_CHILDREN: usize = 3;
const MAX_CHILDREN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProviderCapacity {
    pub(crate) roots: NonZeroUsize,
    pub(crate) children: NonZeroUsize,
}

impl ProviderCapacity {
    fn defaults() -> Result<Self, CapacityError> {
        Ok(Self {
            roots: NonZeroUsize::new(MAX_ROOTS).ok_or(CapacityError::ZeroCapacity)?,
            children: NonZeroUsize::new(DEFAULT_CHILDREN).ok_or(CapacityError::ZeroCapacity)?,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CapacityError {
    #[error("{0}")]
    Catalog(#[from] CatalogError),
    #[error("{origin}: provider_capacity must be an object")]
    NotAnObject { origin: String },
    #[error("{origin}: provider_capacity.roots must be within 1..=64")]
    RootsOutOfRange { origin: String },
    #[error("{origin}: provider_capacity.children must be within 1..=64")]
    ChildrenOutOfRange { origin: String },
    #[error("provider capacity is zero")]
    ZeroCapacity,
}

pub(crate) fn global(service: &Path) -> Result<ProviderCapacity, CapacityError> {
    let Some(environment) = CatalogEnvironment::configured(service)? else {
        // The service can show the existing queued prompt refusal without a
        // catalog home. No execution can use this budget until `read` succeeds.
        return ProviderCapacity::defaults();
    };
    resolve(&CatalogSources::read(service, environment)?, false)
}

pub(crate) fn effective_children(
    service: &Path,
    directory: &Path,
) -> Result<NonZeroUsize, CapacityError> {
    let sources = CatalogSources::discover(service, directory)?;
    Ok(resolve(&sources, true)?.children)
}

fn parse_limit(value: &grapt_config::ConfigValue, max: usize) -> Option<usize> {
    value
        .as_number()
        .and_then(|number| number.as_u64())
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| (1..=max).contains(value))
}

fn resolve(sources: &CatalogSources, narrow: bool) -> Result<ProviderCapacity, CapacityError> {
    let mut user_roots = MAX_ROOTS;
    let mut user_children = DEFAULT_CHILDREN;
    let mut project_children = MAX_CHILDREN;
    for document in &sources.documents {
        let Some(setting) = document.value.get("provider_capacity") else {
            continue;
        };
        let value = setting.value();
        if value.as_object().is_none() {
            return Err(CapacityError::NotAnObject {
                origin: document.source.clone(),
            });
        }
        if user_owned(document.origin) {
            if let Some(roots) = value.get("roots") {
                user_roots = parse_limit(roots.value(), MAX_ROOTS).ok_or_else(|| {
                    CapacityError::RootsOutOfRange {
                        origin: document.source.clone(),
                    }
                })?;
            }
        }
        if let Some(children) = value.get("children") {
            let children = parse_limit(children.value(), MAX_CHILDREN).ok_or_else(|| {
                CapacityError::ChildrenOutOfRange {
                    origin: document.source.clone(),
                }
            })?;
            if user_owned(document.origin) {
                user_children = children;
            } else if narrow {
                project_children = project_children.min(children);
            }
        }
    }
    Ok(ProviderCapacity {
        roots: NonZeroUsize::new(user_roots).ok_or(CapacityError::ZeroCapacity)?,
        children: NonZeroUsize::new(user_children.min(project_children))
            .ok_or(CapacityError::ZeroCapacity)?,
    })
}

#[cfg(test)]
mod tests;
