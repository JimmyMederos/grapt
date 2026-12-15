//! The projects a user's Sessions live in, for PROJECTS and `run --project`.
//!
//! Each project once, newest first, at its project directory: the nearest
//! ancestor of its newest Session's directory that holds `.git`, or the
//! directory itself when Git is absent, as location discovery places it.
//! The profile's own service root is never a project, and a Session placed
//! in or under it never makes one: a Session there would put the agent's
//! tools beside the database and the credential files.

use std::path::{Path, PathBuf};

use grapt_api::wire::{ApplicationFuture, CatalogApplicationError, ProjectListResponseDto};
use grapt_session::SessionListStore;
use serde_json::{json, Value};

use super::application_read::ApplicationRead;
use super::support::invalid;
use super::ServerApplication;

/// The most projects listed; the TUI keeps the same number of catalog rows.
pub(crate) const MAX_PROJECTS: usize = 128;

/// (project, directory) pairs read to find them: four directories a project.
const MAX_LOCATIONS: usize = 4 * MAX_PROJECTS;

impl ServerApplication {
    /// The listing on one pooled snapshot, off the async workers. A store that
    /// answers wrongly is a bad listing; a reader that never came free is
    /// retryable.
    pub(crate) fn project_list(
        &self,
    ) -> ApplicationFuture<ProjectListResponseDto, CatalogApplicationError> {
        self.read_projection(
            |read| {
                list(read).map_err(|error| CatalogApplicationError::InvalidRequest(invalid(error)))
            },
            |detail| match grapt_api::wire::ApplicationUnavailable::try_new("project-list") {
                Ok(unavailable) => CatalogApplicationError::Unavailable(unavailable),
                Err(_) => CatalogApplicationError::InvalidRequest(invalid(detail)),
            },
        )
    }
}

#[derive(Debug, thiserror::Error)]
enum ProjectListError {
    #[error("{0}")]
    Store(#[from] grapt_session::SessionListError),
    #[error("{0}")]
    Decode(#[from] serde_json::Error),
}

/// Reads whatever inbox `read` holds, inside a read projection.
fn list(read: &ApplicationRead<'_, '_>) -> Result<ProjectListResponseDto, ProjectListError> {
    let rows = SessionListStore::over(read.inbox().store_mut()).recent_projects(MAX_LOCATIONS)?;
    let provider_catalog = read.app().catalog_snapshot();
    let service_root = Path::new(&provider_catalog.directory);
    let mut seen = std::collections::HashSet::<String>::new();
    let mut projects = Vec::new();
    for (project, directory, updated) in rows {
        if projects.len() >= MAX_PROJECTS {
            break;
        }
        // Newest first, so the first usable directory is the project's newest.
        if seen.contains(project.as_str()) || within(Path::new(&directory), service_root) {
            continue;
        }
        let worktree = project_directory(Path::new(&directory)).unwrap_or_else(|| directory.into());
        if within(&worktree, service_root) {
            continue;
        }
        seen.insert(project.as_str().to_owned());
        let Some(worktree) = worktree.to_str() else {
            continue;
        };
        projects.push(json!({
            "id": project.as_str(),
            "worktree": worktree,
            "time": {"created": updated, "updated": updated},
            "sandboxes": [],
        }));
    }
    Ok(serde_json::from_value(Value::Array(projects))?)
}

/// The directory location discovery places `directory`'s project at: its
/// repository root, or its own canonical path outside Git; `None`
/// when the directory is gone or unreadable.
pub(crate) fn project_directory(directory: &Path) -> Option<PathBuf> {
    if !std::fs::metadata(directory).ok()?.is_dir() {
        return None;
    }
    match crate::locations::repository_root(directory).ok()? {
        Some(root) => Some(root.to_path_buf()),
        None => std::fs::canonicalize(directory).ok(),
    }
}

/// Whether `path` is `root` or inside it, as written or once resolved.
fn within(path: &Path, root: &Path) -> bool {
    if path.starts_with(root) {
        return true;
    }
    match (std::fs::canonicalize(path), std::fs::canonicalize(root)) {
        (Ok(path), Ok(root)) => path.starts_with(root),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::test_readers::HeldReaders;

    #[test]
    fn the_service_root_and_everything_inside_it_are_never_a_project() {
        let root = Path::new("/srv/profile");
        assert!(within(Path::new("/srv/profile"), root));
        assert!(within(Path::new("/srv/profile/repo"), root));
        assert!(!within(Path::new("/srv/profile-other"), root));
        assert!(!within(Path::new("/srv"), root));
        assert!(!within(Path::new("/"), root));
    }

    /// A listing refused for want of a reader is retryable, never a bad
    /// request, and lists again once a reader is free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_saturated_reader_pool_makes_the_project_list_retryable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let store =
            grapt_store::EventStore::open(&root.path().join("projects.sqlite3"), "projects")?;
        let pool = store.read_pool()?.ok_or("reader pool")?;
        let (app, _driver) = crate::application::test_provider::open(
            root.path(),
            store,
            &crate::production::tests::projection_target()?,
            crate::application::event_hub()?,
            crate::plugin_runtime::PluginRuntime::empty(),
        )?;
        let held = HeldReaders::new(pool)?;
        let busy = app.project_list().await;
        drop(held);
        assert!(
            matches!(busy, Err(CatalogApplicationError::Unavailable(_))),
            "a busy listing was not retryable: {busy:?}"
        );
        app.project_list()
            .await
            .map_err(|error| format!("the listing did not recover: {error:?}"))?;
        Ok(())
    }
}
