//! One Session selection for MCP inspection, resources and operator actions.
use super::{
    connections::{InvalidServer, McpSnapshot, McpSnapshotError, Resolver},
    context,
    session_config::{
        current_via_writer, revision_via_writer, sources_with, Revision, SessionConfigError,
    },
    ServerApplication,
};
use crate::locations::{self, LocationError};
use grapt_api::wire::ProjectCurrentLocationQueryDto;
use grapt_extensions::mcp::folder_key;
use grapt_extensions::{CatalogEnvironment, CatalogError, CatalogSources};
use grapt_types::{path::directory_key, SessionId};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionCatalogError {
    #[error("{0}")]
    RootsRevision(#[from] grapt_extensions::mcp::roots::RootAuthorityError),
    #[error("{0}")]
    Location(#[from] LocationError),
    #[error("catalog sources could not be read: {0}")]
    CatalogSourcesTask(#[source] tokio::task::JoinError),
    #[error("{0}")]
    CatalogSources(#[from] CatalogError),
    #[error("MCP catalog Session ended")]
    SessionEnded,
    #[error("MCP catalog Session is unavailable")]
    SessionUnavailable,
    #[error("MCP catalog location differs from its Session")]
    LocationMismatch,
    #[error("{0}")]
    SessionConfig(#[from] SessionConfigError),
    #[error("Session config changed while reading MCP state; retry")]
    ConfigChangedWhileReading,
    #[error("Session config validation failed: {0}")]
    ValidationTask(#[source] tokio::task::JoinError),
    #[error("Session catalog location could not be read: {0}")]
    LocationTask(#[source] tokio::task::JoinError),
    #[error("Session catalog sources could not be read: {0}")]
    SourcesTask(#[source] tokio::task::JoinError),
}

impl From<SessionCatalogError> for String {
    fn from(error: SessionCatalogError) -> Self {
        error.to_string()
    }
}

pub(crate) struct Selection {
    pub location: locations::ResolvedLocation,
    pub sources: CatalogSources,
    /// Where the selected folder or Session finds its connections now.
    pub registry_key: String,
    /// Where a server added for this selection is registered: a Session's own
    /// key even before its first one, so it never reaches the shared folder.
    pub runtime_key: String,
    pub roots_revision: grapt_extensions::mcp::roots::Revision,
    pub session: Option<SessionId>,
    revision: Revision,
    resolver: Option<Resolver>,
}

impl Selection {
    pub(crate) fn snapshot(&self) -> Result<McpSnapshot, McpSnapshotError> {
        McpSnapshot::strict(self.snapshot_isolated()?)
    }

    pub(crate) fn snapshot_isolated(
        &self,
    ) -> Result<(McpSnapshot, Vec<InvalidServer>), McpSnapshotError> {
        McpSnapshot::read_with(&self.sources, &self.location.directory, self.resolver)
    }

    /// A response that awaited transport startup must not report an old binding.
    pub async fn validate_current(
        &self,
        application: &ServerApplication,
    ) -> Result<(), SessionCatalogError> {
        let Some(session) = self.session.clone() else {
            return Ok(());
        };
        let application = application.clone();
        let expected = self.revision;
        tokio::task::spawn_blocking(move || {
            context::session_record(&application, &session)
                .map_err(|_| SessionCatalogError::SessionEnded)?;
            let current = revision_via_writer(&application.control_gateway(), &session)?;
            if current != expected {
                return Err(SessionCatalogError::ConfigChangedWhileReading);
            }
            Ok(())
        })
        .await
        .map_err(SessionCatalogError::ValidationTask)?
    }
}

/// Where a request applies, without reading any configuration there. For an
/// edit to user configuration, on which a repository's own files have no say.
pub(crate) async fn location(
    application: &ServerApplication,
    query: &ProjectCurrentLocationQueryDto,
) -> Result<locations::ResolvedLocation, SessionCatalogError> {
    let Some(session) = query.session().as_present().map(|id| id.as_inner().clone()) else {
        return Ok(locations::resolve(&application.catalog_snapshot(), query).await?);
    };
    let app = application.clone();
    let query = query.clone();
    let directory = tokio::task::spawn_blocking(move || session_directory(&app, &session, &query))
        .await
        .map_err(SessionCatalogError::LocationTask)??;
    Ok(locations::resolve_directory(&directory).await?)
}

/// The directory a Session is placed in; a location named beside it must agree.
fn session_directory(
    application: &ServerApplication,
    session: &SessionId,
    query: &ProjectCurrentLocationQueryDto,
) -> Result<String, SessionCatalogError> {
    let record = context::session_record(application, session)
        .map_err(|_| SessionCatalogError::SessionUnavailable)?;
    let directory = record.placement.directory();
    if query.location().as_value().is_some_and(|location| {
        location.workspace().as_value().is_some()
            || location
                .directory()
                .as_value()
                .is_some_and(|path| directory_key(path.as_str()) != directory_key(directory))
    }) {
        return Err(SessionCatalogError::LocationMismatch);
    }
    Ok(directory.to_owned())
}

pub(crate) async fn select(
    application: &ServerApplication,
    query: &ProjectCurrentLocationQueryDto,
) -> Result<Selection, SessionCatalogError> {
    let roots_revision = application.mcp.roots_revision()?;
    let service = application.catalog_snapshot().directory.clone();
    let Some(session) = query.session().as_present().map(|id| id.as_inner().clone()) else {
        let location = locations::resolve(&application.catalog_snapshot(), query).await?;
        let directory = location.directory.clone();
        let sources = tokio::task::spawn_blocking(move || {
            CatalogSources::read(
                Path::new(&directory),
                CatalogEnvironment::read(Path::new(&service))?,
            )
        })
        .await
        .map_err(SessionCatalogError::CatalogSourcesTask)??;
        let registry_key = folder_key(&location.directory);
        return Ok(Selection {
            roots_revision,
            sources,
            runtime_key: registry_key.clone(),
            registry_key,
            location,
            session: None,
            revision: Revision::Folder,
            resolver: application.mcp.stateengine_resolver,
        });
    };
    let app = application.clone();
    let target = session.clone();
    let query = query.clone();
    let (directory, expected) = tokio::task::spawn_blocking(move || {
        let directory = session_directory(&app, &target, &query)?;
        let expected = revision_via_writer(&app.control_gateway(), &target)?;
        Ok::<_, SessionCatalogError>((directory, expected))
    })
    .await
    .map_err(SessionCatalogError::LocationTask)??;
    let location = locations::resolve_directory(&directory).await?;
    let gateway = application.control_gateway();
    let target = session.clone();
    let source_directory = directory.clone();
    let sources = tokio::task::spawn_blocking(move || {
        sources_with(
            || current_via_writer(&gateway, &target),
            &target,
            Path::new(&service),
            Path::new(&source_directory),
        )
    })
    .await
    .map_err(SessionCatalogError::SourcesTask)??;
    let selection = Selection {
        roots_revision,
        sources,
        registry_key: expected.location(&application.mcp, &session, &directory),
        runtime_key: expected.runtime_key(&session, &directory),
        resolver: expected.resolver(&application.mcp),
        location,
        session: Some(session),
        revision: expected,
    };
    selection.validate_current(application).await?;
    Ok(selection)
}
