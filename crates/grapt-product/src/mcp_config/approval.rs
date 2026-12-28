//! Preview and confirm exactly the project declaration selected by the catalog.
use super::{
    ApplicationFuture, Edit, InvalidRequestErrorDto, ProjectCurrentLocationQueryDto,
    ServerApplication,
};
use crate::application::{
    connections::{project_approval::ProjectServer, McpSnapshot, McpSnapshotError},
    session_catalog,
    support::invalid,
};
use grapt_api::wire::{BoundedString, McpApprovalPreviewDto};
use grapt_extensions::CatalogSources;
use grapt_types::Secret;

#[derive(Debug, thiserror::Error)]
pub(super) enum ApprovalEditError {
    #[error("{0}")]
    Snapshot(#[from] McpSnapshotError),
    #[error("Project MCP server is not approved. Run /mcp approve {0} first.")]
    ProjectNotApproved(String),
    #[error("MCP project declaration is unavailable")]
    ProjectUnavailable,
    #[error("MCP declaration changed after its preview; inspect and approve it again")]
    FingerprintMismatch,
}

fn selected(
    sources: &CatalogSources,
    location: &str,
    name: &str,
) -> Result<Option<ProjectServer>, McpSnapshotError> {
    Ok(McpSnapshot::read(sources, location)?
        .project_servers
        .remove(name))
}

pub(crate) fn enabled_edit(
    mut snapshot: McpSnapshot,
    name: &str,
    enabled: bool,
) -> Result<Edit, ApprovalEditError> {
    if snapshot.is_bundled(name) && !enabled {
        return Ok(Edit::DisableBundled);
    }
    let Some(project) = snapshot.project_servers.remove(name) else {
        return Ok(Edit::SetEnabled(enabled));
    };
    if !project.approved {
        return Err(ApprovalEditError::ProjectNotApproved(name.to_owned()));
    }
    Ok(Edit::ProjectApproval {
        fingerprint: project.fingerprint,
        enabled,
    })
}

pub(crate) fn approve_edit(
    sources: &CatalogSources,
    location: &str,
    name: &str,
    expected: &str,
) -> Result<Edit, ApprovalEditError> {
    let project =
        selected(sources, location, name)?.ok_or(ApprovalEditError::ProjectUnavailable)?;
    if project.fingerprint != expected {
        return Err(ApprovalEditError::FingerprintMismatch);
    }
    Ok(Edit::ProjectApproval {
        fingerprint: project.fingerprint,
        enabled: true,
    })
}

pub(crate) fn preview(
    application: ServerApplication,
    name: String,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<McpApprovalPreviewDto, InvalidRequestErrorDto> {
    Box::pin(async move {
        let selection = session_catalog::select(&application, &query)
            .await
            .map_err(invalid)?;
        let project = selected(&selection.sources, &selection.location.directory, &name)
            .map_err(invalid)?
            .ok_or_else(|| invalid("MCP project declaration is unavailable"))?;
        selection
            .validate_current(&application)
            .await
            .map_err(invalid)?;
        Ok(McpApprovalPreviewDto {
            fingerprint: BoundedString::try_new(project.fingerprint).map_err(invalid)?,
            source: BoundedString::try_new(project.source).map_err(invalid)?,
            directory: BoundedString::try_new(selection.location.directory).map_err(invalid)?,
            description: Secret::new(BoundedString::try_new(project.summary).map_err(invalid)?),
            approved: project.approved,
        })
    })
}
