//! Build the durable Session seed a create request describes.
//!
//! Session creation has two responsibilities that change for different reasons:
//! resolving what a request ASKS FOR into a validated seed, and committing that
//! seed. This module is the first. Keeping it separate is what lets a create
//! request grow coordinates — a launch mode today — without the transport
//! handler growing with it.
//!
//! # The launch mode is recorded, never inferred here
//!
//! A client that states how it launched gets that recorded on the seed, and
//! [`create_session`](grapt_session::create_session) writes it durably with the
//! seed. A client that states nothing leaves it absent on purpose: the reader
//! then decides from window presence, which is the older clients' fallback. This
//! module therefore never guesses a mode.

use std::path::{Path, PathBuf};

use grapt_api::wire::{InvalidRequestErrorDto, ProjectCurrentLocationQueryDto};
use grapt_session::SessionSeed;
use grapt_types::SessionId;
use serde_json::{json, Value};

use crate::application::{selection, ServerApplication};
use crate::locations;
use crate::tools::sandbox::private_paths;
use crate::wire_dto::{decode, invalid};
use grapt_extensions::CatalogEnvironment;

/// Everything a validated create request needs, plus what it asked to record.
pub(crate) struct PreparedCreate {
    pub(crate) seed: SessionSeed,
}

impl ServerApplication {
    /// Resolve a create request into a validated seed.
    ///
    /// Location and model are resolved through the catalog because the request
    /// names them and the caller cannot; agent and id are validated because a
    /// request that names an unusable one must be refused by field, not turned
    /// into a Session nobody can use.
    pub(crate) async fn prepare_create(
        &self,
        request: &Value,
        requested_id: Option<SessionId>,
        launch: Option<grapt_types::SessionLaunch>,
    ) -> Result<PreparedCreate, InvalidRequestErrorDto> {
        let location = match request.get("location").filter(|value| !value.is_null()) {
            Some(value) => json!({"location": {
                "directory": value.get("directory"),
                "workspace": value.get("workspaceID"),
            }}),
            None => json!({}),
        };
        let query = decode::<ProjectCurrentLocationQueryDto>(location).map_err(invalid)?;
        let location = query.location().as_value();
        let placement = if location.is_some_and(|location| {
            location.directory().as_value().is_some() || location.workspace().as_value().is_some()
        }) {
            locations::resolve(&self.catalog_snapshot(), &query).await
        } else {
            let service = self.service_root.clone();
            let directory = tokio::task::spawn_blocking(move || launch_workspace(&service))
                .await
                .map_err(|error| invalid(format!("session workspace resolution failed: {error}")))?
                .map_err(invalid)?;
            locations::resolve_default(&directory, &query).await
        }
        .map_err(invalid)?;
        if let Some(agent) = request.get("agent").and_then(Value::as_str) {
            selection::validate_agent(
                self.plugins.service_root(),
                Path::new(&placement.directory),
                agent,
                false,
            )
            .map_err(invalid)?;
        }
        let mut seed = SessionSeed::new(placement.project, placement.directory, "New session")
            .map_err(invalid)?;
        if let Some(id) = requested_id {
            seed = seed.with_requested_id(id).map_err(invalid)?;
        }
        if let Some(agent) = request.get("agent").and_then(Value::as_str) {
            seed = seed.with_agent(agent).map_err(invalid)?;
        }
        if let Some(model) = request.get("model").filter(|value| !value.is_null()) {
            let model = selection::resolve_model_settled(self, model)
                .await
                .map_err(invalid)?;
            seed = seed.with_model(model).map_err(invalid)?;
        }
        // A client that stated its launch mode gets it recorded on the Session,
        // so a window that later attaches and leaves cannot stop a Session
        // launched to run alone.
        if let Some(launch) = launch {
            seed = seed.with_launch(launch);
        }
        Ok(PreparedCreate { seed })
    }
}

#[derive(Debug, thiserror::Error)]
enum LaunchWorkspaceError {
    #[error("service working directory is unavailable: {0}. Supply location.directory")]
    WorkingDirectoryUnavailable(#[source] std::io::Error),
    #[error("{0}")]
    Environment(#[from] grapt_extensions::CatalogError),
    #[error("default session directory is not UTF-8. Supply location.directory")]
    NonUtf8Directory,
    #[error("{0}")]
    PrivatePaths(#[from] crate::tools::sandbox::SandboxConfigError),
    #[error("default session directory is private or a filesystem root. Supply location.directory outside the service root and protected credential directories")]
    PrivateOrRootDirectory,
}

fn launch_workspace(service: &Path) -> Result<String, LaunchWorkspaceError> {
    let directory = std::env::current_dir()
        .and_then(std::fs::canonicalize)
        .map_err(LaunchWorkspaceError::WorkingDirectoryUnavailable)?;
    let environment = CatalogEnvironment::read(service)?;
    let directory = match environment.isolation_ceiling() {
        Some(root) if !directory.starts_with(root) => root,
        Some(_) | None => &directory,
    };
    let directory = directory
        .to_str()
        .ok_or(LaunchWorkspaceError::NonUtf8Directory)?;
    let key = |path: &str| PathBuf::from(grapt_types::path::comparison_key(path));
    let workspace = key(directory);
    let (_, denied) = private_paths(&environment)?;
    if workspace.parent().is_none()
        || denied.iter().any(|denied| {
            denied
                .to_str()
                .is_none_or(|denied| workspace.starts_with(key(denied)))
        })
    {
        return Err(LaunchWorkspaceError::PrivateOrRootDirectory);
    }
    Ok(directory.to_owned())
}
