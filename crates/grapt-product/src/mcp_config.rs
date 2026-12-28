//! Persistent user configuration, separate from temporary ACP registrations.
mod approval;
pub(crate) use approval::preview;

use crate::application::{session_catalog, support::invalid, ServerApplication};
use grapt_api::wire::{
    ApplicationFuture, InvalidRequestErrorDto, McpConfigurationRequestDto, NoContent,
    ProjectCurrentLocationQueryDto,
};
use grapt_extensions::user_config::{edit, file};
use grapt_extensions::CatalogEnvironment;
use std::path::Path;

pub(crate) enum Edit {
    Add(serde_json::Value),
    Remove,
    SetEnabled(bool),
    DisableBundled,
    ProjectApproval { fingerprint: String, enabled: bool },
    RevokeProjectApproval,
}

pub(crate) fn request(
    application: ServerApplication,
    name: String,
    query: ProjectCurrentLocationQueryDto,
    request: McpConfigurationRequestDto,
) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
    Box::pin(async move {
        let selection = session_catalog::select(&application, &query)
            .await
            .map_err(invalid)?;
        let environment =
            CatalogEnvironment::read(Path::new(&application.catalog_snapshot().directory))
                .map_err(invalid)?;
        let edit = match request {
            McpConfigurationRequestDto::Add { config } => {
                Edit::Add(serde_json::to_value(config).map_err(invalid)?)
            }
            McpConfigurationRequestDto::Remove {} => Edit::Remove,
            McpConfigurationRequestDto::SetEnabled { enabled } => {
                approval::enabled_edit(selection.snapshot().map_err(invalid)?, &name, enabled)
                    .map_err(invalid)?
            }
            McpConfigurationRequestDto::ApproveProject { fingerprint } => approval::approve_edit(
                &selection.sources,
                &selection.location.directory,
                &name,
                fingerprint.as_str(),
            )
            .map_err(invalid)?,
            McpConfigurationRequestDto::RevokeProjectApproval {} => Edit::RevokeProjectApproval,
        };
        selection
            .validate_current(&application)
            .await
            .map_err(invalid)?;
        // User server edits apply to every workspace. Project approval edits
        // apply to every private Session scope of this exact workspace.
        let workspace = matches!(
            edit,
            Edit::RevokeProjectApproval | Edit::ProjectApproval { .. }
        )
        .then_some(selection.location.directory.as_str());
        let roots_edit = application
            .mcp
            .edit_roots(workspace, &name)
            .map_err(invalid)?;
        tokio::task::spawn_blocking(move || {
            let _roots_edit = roots_edit;
            update(environment, &selection.location.directory, &name, &edit)
        })
        .await
        .map_err(|_| invalid("MCP configuration writer could not finish"))?
        .map_err(invalid)?;
        Ok(NoContent)
    })
}

#[derive(Debug, thiserror::Error)]
enum McpConfigUpdateError {
    #[error("{0}")]
    Publish(#[from] file::PublishError),
    #[error("{0}")]
    Edit(#[from] edit::EditError),
    #[error("{0}")]
    Bounds(#[from] grapt_extensions::CatalogError),
    #[error("{0}")]
    Decode(#[from] grapt_config::JsoncError),
    #[error("{0}")]
    Snapshot(#[from] crate::connections::McpSnapshotError),
}

fn update(
    environment: CatalogEnvironment,
    location: &str,
    name: &str,
    request: &Edit,
) -> Result<(), McpConfigUpdateError> {
    file::publish_typed(environment, move |bytes, path, environment| {
        let output = match request {
            Edit::Add(value) => edit::server(bytes, name, Some(value)),
            Edit::Remove => edit::server(bytes, name, None),
            Edit::SetEnabled(enabled) => edit::enabled(bytes, name, *enabled),
            // Recheck under the writer lock. A concurrent user edit keeps
            // its command, arguments, environment and discovery preferences.
            Edit::DisableBundled => match edit::enabled(bytes, name, false) {
                Err(edit::EditError::MissingDeclaration) => {
                    edit::server(bytes, name, Some(&serde_json::json!({"enabled":false})))
                }
                result => result,
            },
            Edit::ProjectApproval {
                fingerprint,
                enabled,
            } => edit::approval(
                bytes,
                location,
                name,
                Some(&serde_json::json!({"fingerprint":fingerprint,"enabled":enabled})),
            ),
            Edit::RevokeProjectApproval => edit::approval(
                bytes,
                location,
                name,
                Some(&serde_json::json!({"revoked":true})),
            ),
        }?;
        validate(&output, path, environment, location)?;
        Ok::<_, McpConfigUpdateError>((output, ()))
    })??;
    Ok(())
}

// Validation uses the catalog's existing declaration fold, without creating a
// transport or treating these not-yet-published bytes as trusted configuration.
fn validate(
    bytes: &[u8],
    path: &Path,
    environment: CatalogEnvironment,
    location: &str,
) -> Result<(), McpConfigUpdateError> {
    use grapt_extensions::{bounds, CatalogDocument, CatalogSources};
    let value = grapt_config::decode(bytes, bounds()?)?.into_value();
    let sources = CatalogSources {
        directory: Path::new(location).to_path_buf(),
        documents: vec![CatalogDocument {
            directory: environment.config.clone(),
            source: path.to_string_lossy().into_owned(),
            origin: grapt_plugin::PluginOrigin::Unknown,
            value,
        }],
        document_paths: vec![path.to_path_buf()],
        command_sources: Vec::new(),
        skill_directories: Vec::new(),
        environment,
    };
    crate::connections::McpSnapshot::read(&sources, location)?;
    Ok(())
}
