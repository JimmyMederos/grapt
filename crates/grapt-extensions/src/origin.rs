//! Source provenance stays separate from catalog selection and precedence.
use std::path::{Path, PathBuf};

use crate::{CatalogError, DOCUMENT_BYTES, MAX_ANCESTORS};

/// Selection and ordering do not promote repository bytes to user authority.
/// In particular a service root or explicitly selected file under `.grapt`
/// retains Project origin before the plugin/MCP and permission folds see it.
pub fn source_origin(
    path: &Path,
    origin: grapt_plugin::PluginOrigin,
    directory: &Path,
    service_root: &Path,
) -> Result<grapt_plugin::PluginOrigin, CatalogError> {
    let ceiling = catalog_ceiling(service_root)?;
    source_origin_below(path, origin, directory, service_root, ceiling.as_deref())
}

pub fn source_origin_below(
    path: &Path,
    origin: grapt_plugin::PluginOrigin,
    directory: &Path,
    service_root: &Path,
    ceiling: Option<&Path>,
) -> Result<grapt_plugin::PluginOrigin, CatalogError> {
    use grapt_plugin::PluginOrigin;
    if origin == PluginOrigin::Project {
        return Ok(origin);
    }
    // A repository approval never promotes its captured document to global
    // authority, even if the mutable pathname is removed or redirected later.
    if !matches!(
        grapt_platform::profile_configuration::frozen(path, DOCUMENT_BYTES).map_err(|error| {
            CatalogError::Approval {
                what: "configuration origin",
                kind: error.kind(),
            }
        })?,
        grapt_platform::profile_configuration::FrozenRead::Unbound
    ) {
        return Ok(PluginOrigin::Project);
    }
    let unresolved = |what| {
        move |error: std::io::Error| CatalogError::Unresolved {
            what,
            kind: error.kind(),
        }
    };
    let canonical = std::fs::canonicalize(path).map_err(unresolved("configuration origin"))?;
    let boundary = ceiling
        .map(std::fs::canonicalize)
        .transpose()
        .map_err(unresolved("catalog fixture boundary"))?
        .filter(|root| canonical.starts_with(root));
    // Either project directory name marks a repository profile.
    let profile_component = |path: &Path| {
        path.components().any(|part| {
            part.as_os_str()
                .to_str()
                .is_some_and(crate::legacy_names::is_project_directory)
        })
    };
    let physical = boundary
        .as_deref()
        .and_then(|root| canonical.strip_prefix(root).ok())
        .unwrap_or(&canonical);
    let spelling = if let Some(root) = &boundary {
        catalog_ceiling_spelling(path, root, MAX_ANCESTORS)?
    } else {
        path
    };
    if profile_component(spelling) || profile_component(physical) {
        return Ok(PluginOrigin::Project);
    }
    let project = std::fs::canonicalize(directory).map_err(unresolved("project origin"))?;
    let service = crate::authority_path::resolve(service_root)?;
    let project_key =
        grapt_types::path::comparison_key(project.to_str().ok_or(CatalogError::NotUtf8 {
            what: "project origin",
        })?);
    // The spelling counts as much as the target: a link inside the project or
    // a checkout stays repository-owned wherever it points.
    let written = written(path);
    if project_key != grapt_types::path::comparison_key(&service)
        && (canonical.starts_with(&project)
            || written.starts_with(&project)
            || written.starts_with(directory))
    {
        return Ok(PluginOrigin::Project);
    }
    if written_inside_repository(path, ceiling)? {
        return Ok(PluginOrigin::Project);
    }
    // Startup catalog refreshes use the service root as their directory,
    // before a project is opened. A profile inside a checkout is still not
    // global merely because no project-location argument has arrived yet.
    for ancestor in canonical.ancestors().skip(1).take(MAX_ANCESTORS) {
        let marker = ancestor.join(".git");
        match std::fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.is_dir() && grapt_sandbox::vacant(&marker) => {}
            Ok(_) => return Ok(PluginOrigin::Project),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CatalogError::Unreadable {
                    what: "repository origin",
                    kind: error.kind(),
                })
            }
        }
        // Markers inside the fixture, including one at its root, still count.
        if boundary.as_deref() == Some(ancestor) {
            break;
        }
    }
    Ok(origin)
}

/// Only testkit builds read `GRAPT_TEST_CATALOG_ROOT`. A normal server always
/// walks through the filesystem root, regardless of Git's ambient discovery ceilings.
pub fn catalog_ceiling(
    service_root: &std::path::Path,
) -> Result<Option<std::path::PathBuf>, CatalogError> {
    #[cfg(feature = "loopback-provider-testkit")]
    {
        let Some(raw) = std::env::var_os("GRAPT_TEST_CATALOG_ROOT") else {
            return Ok(None);
        };
        let path = std::path::PathBuf::from(raw);
        if !path.is_absolute() || path.as_os_str().len() > 4096 {
            return Err(CatalogError::FixtureRootUnbounded);
        }
        let unresolved = |what| {
            move |error: std::io::Error| CatalogError::Unresolved {
                what,
                kind: error.kind(),
            }
        };
        let root = std::fs::canonicalize(path).map_err(unresolved("catalog fixture root"))?;
        let service =
            std::fs::canonicalize(service_root).map_err(unresolved("catalog fixture service"))?;
        if !service.starts_with(&root) {
            return Err(CatalogError::FixtureRootOutside);
        }
        Ok(Some(root))
    }
    #[cfg(not(feature = "loopback-provider-testkit"))]
    {
        let _ = service_root;
        Ok(None)
    }
}

/// Resolve the isolation boundary in the source's own spelling. An aliased
/// root must not erase a `.grapt` component that itself aliases a plain dir.
fn catalog_ceiling_spelling<'a>(
    path: &'a std::path::Path,
    root: &std::path::Path,
    max_ancestors: usize,
) -> Result<&'a std::path::Path, CatalogError> {
    let mut relative = path;
    for ancestor in path.ancestors().skip(1).take(max_ancestors) {
        let canonical =
            std::fs::canonicalize(ancestor).map_err(|error| CatalogError::Unresolved {
                what: "fixture spelling",
                kind: error.kind(),
            })?;
        if canonical == root {
            // Keep the outermost matching spelling, including `.grapt/..`
            // components between equivalent spellings of the same boundary.
            relative = path
                .strip_prefix(ancestor)
                .map_err(|_| CatalogError::FixtureSpelling)?;
        }
    }
    Ok(relative)
}

#[cfg(test)]
mod tests;

/// Whether `path`, read as written rather than resolved, lies inside a
/// repository checkout: a link inside a checkout that points out of it still
/// belongs to the checkout.
pub fn written_inside_repository(
    path: &Path,
    ceiling: Option<&Path>,
) -> Result<bool, CatalogError> {
    let written = written(path);
    // A fixture boundary bounds the walk under any spelling, an alias included.
    let boundary = ceiling.and_then(|root| std::fs::canonicalize(root).ok());
    for ancestor in written.ancestors().skip(1).take(MAX_ANCESTORS) {
        let marker = ancestor.join(".git");
        match std::fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.is_dir() && grapt_sandbox::vacant(&marker) => {}
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CatalogError::Unreadable {
                    what: "repository origin",
                    kind: error.kind(),
                })
            }
        }
        if ceiling == Some(ancestor)
            || boundary.as_deref().is_some_and(|root| {
                std::fs::canonicalize(ancestor).is_ok_and(|resolved| resolved == root)
            })
        {
            break;
        }
    }
    Ok(false)
}

/// `path` as written, with `.` dropped and `..` applied, never resolved.
pub fn written(path: &Path) -> PathBuf {
    let mut written = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                written.pop();
            }
            std::path::Component::CurDir => {}
            part => written.push(part),
        }
    }
    written
}
