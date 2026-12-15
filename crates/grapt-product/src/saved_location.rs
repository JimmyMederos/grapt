//! A saved Session supplies its binding; Git is optional repository metadata.
use std::path::Path;

use grapt_api::wire::ProjectCurrentLocationQueryDto;

use crate::application::{projects, ServerApplication};
use crate::locations::{self, LocationError, ResolvedLocation, MAX_PATH_BYTES};

#[derive(Debug, thiserror::Error)]
pub(crate) enum SavedLocationError {
    #[error("{0}")]
    Location(#[from] LocationError),
    #[error("Session location is absent")]
    MissingLocation,
    #[error("Session workspace context is not supported")]
    UnsupportedWorkspace,
    #[error("Session directory is absent")]
    MissingDirectory,
    #[error("Session directory exceeds its byte bound")]
    DirectoryBoundExceeded,
    #[error("{0}")]
    LocationRef(#[from] grapt_types::LocationRefError),
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    SessionStore(#[from] grapt_session::SessionStoreError),
    #[error("Session location lookup failed: {0}")]
    LookupJoin(#[from] tokio::task::JoinError),
    #[error("Saved Session directory is unreadable")]
    SavedDirectoryUnreadable,
    #[error("Session directory is unreadable: {0}")]
    DirectoryCanonicalize(#[source] std::io::Error),
    #[error("Saved Session directory is unreadable: {0}")]
    SavedCanonicalize(#[source] std::io::Error),
    #[error("Session repository boundary is unreadable: {0}")]
    BoundaryCanonicalize(#[source] std::io::Error),
    #[error("Requested directory differs from the saved Session checkout")]
    CheckoutMismatch,
    #[error("Session repository boundary is not UTF-8")]
    BoundaryNotUtf8,
    #[error("Saved Session location exceeds its byte bound")]
    SavedLocationBoundExceeded,
}

pub(crate) async fn resolve_for(
    application: &ServerApplication,
    query: &ProjectCurrentLocationQueryDto,
) -> Result<ResolvedLocation, SavedLocationError> {
    let Some(session) = query.session().as_present() else {
        return Ok(locations::resolve(&application.catalog_snapshot(), query).await?);
    };
    let requested = query
        .location()
        .as_value()
        .ok_or(SavedLocationError::MissingLocation)?;
    if requested.workspace().as_value().is_some() {
        return Err(SavedLocationError::UnsupportedWorkspace);
    }
    let directory = requested
        .directory()
        .as_value()
        .ok_or(SavedLocationError::MissingDirectory)?;
    if directory.as_str().len() > MAX_PATH_BYTES {
        return Err(SavedLocationError::DirectoryBoundExceeded);
    }
    grapt_types::LocationRef::new(directory.as_str(), None)?;
    // This is the same canonical record as SessionGet, never a client-supplied
    // project ID or a Session inferred from whichever cwd happens to match.
    let session = session.as_inner().clone();
    let directory = directory.as_str().to_owned();
    let gateway = application.control_gateway();
    tokio::task::spawn_blocking(move || {
        let record = gateway.exclusive_blocking(move |inbox| {
            grapt_session::SessionStore::over(inbox.store()).record(&session)
        })??;
        resolve_saved(record, &directory)
    })
    .await?
}

fn resolve_saved(
    record: grapt_session::SessionRecord,
    directory: &str,
) -> Result<ResolvedLocation, SavedLocationError> {
    let saved = Path::new(record.placement.directory());
    let boundary =
        projects::project_directory(saved).ok_or(SavedLocationError::SavedDirectoryUnreadable)?;
    let actual =
        std::fs::canonicalize(directory).map_err(SavedLocationError::DirectoryCanonicalize)?;
    let saved_path = std::fs::canonicalize(saved).map_err(SavedLocationError::SavedCanonicalize)?;
    let root =
        std::fs::canonicalize(&boundary).map_err(SavedLocationError::BoundaryCanonicalize)?;
    if actual != saved_path && actual != root {
        return Err(SavedLocationError::CheckoutMismatch);
    }
    let project_directory = boundary
        .to_str()
        .ok_or(SavedLocationError::BoundaryNotUtf8)?;
    if project_directory.len() > MAX_PATH_BYTES
        || record.placement.directory().len() > MAX_PATH_BYTES
    {
        return Err(SavedLocationError::SavedLocationBoundExceeded);
    }
    Ok(ResolvedLocation {
        directory: record.placement.directory().to_owned(),
        project: record.project,
        project_directory: project_directory.to_owned(),
    })
}

#[cfg(test)]
mod tests;
