//! User-owned child concurrency, with project configuration allowed only to narrow.
use grapt_extensions::{user_owned, CatalogEnvironment, CatalogError, CatalogSources};
use std::num::NonZeroUsize;
use std::path::Path;

/// The provider defaults to four total threads and subtracts the root execution.
const DEFAULT_CHILDREN: usize = 3;
const MAX_CHILDREN: usize = 64;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CapacityError {
    #[error("{0}")]
    Catalog(#[from] CatalogError),
    #[error("{origin}: provider_capacity must be an object")]
    NotAnObject { origin: String },
    #[error("{origin}: provider_capacity.children must be within 1..=64")]
    ChildrenOutOfRange { origin: String },
    #[error("child provider capacity is zero")]
    ZeroCapacity,
}

pub(crate) fn global(service: &Path) -> Result<NonZeroUsize, CapacityError> {
    let Some(environment) = CatalogEnvironment::configured(service)? else {
        // The service can show the existing queued prompt refusal without a
        // catalog home. No execution can use this budget until `read` succeeds.
        return NonZeroUsize::new(DEFAULT_CHILDREN).ok_or(CapacityError::ZeroCapacity);
    };
    resolve(&CatalogSources::read(service, environment)?, false)
}

pub(crate) fn effective(service: &Path, directory: &Path) -> Result<NonZeroUsize, CapacityError> {
    read(service, directory, true)
}

fn read(service: &Path, directory: &Path, narrow: bool) -> Result<NonZeroUsize, CapacityError> {
    let sources = CatalogSources::discover(service, directory)?;
    resolve(&sources, narrow)
}

fn resolve(sources: &CatalogSources, narrow: bool) -> Result<NonZeroUsize, CapacityError> {
    let mut user = DEFAULT_CHILDREN;
    let mut project = MAX_CHILDREN;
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
        let Some(children) = value.get("children") else {
            continue;
        };
        let children = children
            .value()
            .as_number()
            .and_then(|number| number.as_u64())
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| (1..=MAX_CHILDREN).contains(value))
            .ok_or_else(|| CapacityError::ChildrenOutOfRange {
                origin: document.source.clone(),
            })?;
        if user_owned(document.origin) {
            user = children;
        } else if narrow {
            project = project.min(children);
        }
    }
    NonZeroUsize::new(user.min(project)).ok_or(CapacityError::ZeroCapacity)
}

#[cfg(test)]
mod tests;
