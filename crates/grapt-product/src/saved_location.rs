//! A saved Session supplies its binding; Git is optional repository metadata.
use std::path::Path;

use grapt_api::wire::ProjectCurrentLocationQueryDto;

use crate::application::{projects, ServerApplication};
use crate::locations::{self, ResolvedLocation, MAX_PATH_BYTES};

pub(crate) async fn resolve_for(
    application: &ServerApplication,
    query: &ProjectCurrentLocationQueryDto,
) -> Result<ResolvedLocation, String> {
    let Some(session) = query.session().as_present() else {
        return locations::resolve(&application.catalog_snapshot(), query)
            .await
            .map_err(String::from);
    };
    let requested = query
        .location()
        .as_value()
        .ok_or("Session location is absent")?;
    if requested.workspace().as_value().is_some() {
        return Err("Session workspace context is not supported".into());
    }
    let directory = requested
        .directory()
        .as_value()
        .ok_or("Session directory is absent")?;
    if directory.as_str().len() > MAX_PATH_BYTES {
        return Err("Session directory exceeds its byte bound".into());
    }
    grapt_types::LocationRef::new(directory.as_str(), None).map_err(|error| error.to_string())?;
    // This is the same canonical record as SessionGet, never a client-supplied
    // project ID or a Session inferred from whichever cwd happens to match.
    let session = session.as_inner().clone();
    let directory = directory.as_str().to_owned();
    let gateway = application.control_gateway();
    tokio::task::spawn_blocking(move || {
        let record = gateway
            .exclusive_blocking(move |inbox| {
                grapt_session::SessionStore::over(inbox.store()).record(&session)
            })
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        resolve_saved(record, &directory)
    })
    .await
    .map_err(|error| format!("Session location lookup failed: {error}"))?
}

fn resolve_saved(
    record: grapt_session::SessionRecord,
    directory: &str,
) -> Result<ResolvedLocation, String> {
    let saved = Path::new(record.placement.directory());
    let boundary =
        projects::project_directory(saved).ok_or("Saved Session directory is unreadable")?;
    let actual = std::fs::canonicalize(directory)
        .map_err(|error| format!("Session directory is unreadable: {error}"))?;
    let saved_path = std::fs::canonicalize(saved)
        .map_err(|error| format!("Saved Session directory is unreadable: {error}"))?;
    let root = std::fs::canonicalize(&boundary)
        .map_err(|error| format!("Session repository boundary is unreadable: {error}"))?;
    if actual != saved_path && actual != root {
        return Err("Requested directory differs from the saved Session checkout".into());
    }
    let project_directory = boundary
        .to_str()
        .ok_or("Session repository boundary is not UTF-8")?;
    if project_directory.len() > MAX_PATH_BYTES
        || record.placement.directory().len() > MAX_PATH_BYTES
    {
        return Err("Saved Session location exceeds its byte bound".into());
    }
    Ok(ResolvedLocation {
        directory: record.placement.directory().to_owned(),
        project: record.project,
        project_directory: project_directory.to_owned(),
    })
}

#[cfg(test)]
mod tests;
