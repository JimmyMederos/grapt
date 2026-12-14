//! One Session selection for MCP inspection, resources and operator actions.
use super::{
    context,
    session_config::{current_via_writer, key_for_revision, sources_with},
    ServerApplication,
};
use crate::locations;
use grapt_api::wire::ProjectCurrentLocationQueryDto;
use grapt_extensions::{CatalogEnvironment, CatalogSources};
use grapt_types::SessionId;
use std::path::Path;

pub(crate) struct Selection {
    pub location: locations::ResolvedLocation,
    pub sources: CatalogSources,
    pub registry_key: String,
    pub roots_revision: grapt_extensions::mcp::roots::Revision,
    pub session: Option<SessionId>,
    revision: Option<u64>,
}

impl Selection {
    /// A response that awaited transport startup must not report an old binding.
    pub async fn validate_current(&self, application: &ServerApplication) -> Result<(), String> {
        let Some(session) = self.session.clone() else {
            return Ok(());
        };
        let application = application.clone();
        let expected = self.revision;
        tokio::task::spawn_blocking(move || {
            context::session_record(&application, &session)
                .map_err(|_| "MCP catalog Session ended")?;
            let current = current_via_writer(&application.control_gateway(), &session)?;
            if current.map(|binding| binding.sequence) != expected {
                return Err("Session config changed while reading MCP state; retry".into());
            }
            Ok(())
        })
        .await
        .map_err(|error| format!("Session config validation failed: {error}"))?
    }
}

pub(crate) async fn select(
    application: &ServerApplication,
    query: &ProjectCurrentLocationQueryDto,
) -> Result<Selection, String> {
    let roots_revision = application
        .mcp
        .roots_revision()
        .map_err(|error| error.to_string())?;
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
        .map_err(|error| format!("catalog sources could not be read: {error}"))?
        .map_err(|error| error.to_string())?;
        return Ok(Selection {
            roots_revision,
            sources,
            registry_key: location.directory.clone(),
            location,
            session: None,
            revision: None,
        });
    };
    let app = application.clone();
    let target = session.clone();
    let query = query.clone();
    let (directory, expected) = tokio::task::spawn_blocking(move || {
        let record = context::session_record(&app, &target)
            .map_err(|_| "MCP catalog Session is unavailable")?;
        let directory = record.placement.directory();
        if query.location().as_value().is_some_and(|location| {
            location.workspace().as_value().is_some()
                || location
                    .directory()
                    .as_value()
                    .is_some_and(|path| path.as_str() != directory)
        }) {
            return Err("MCP catalog location differs from its Session".into());
        }
        let expected =
            current_via_writer(&app.control_gateway(), &target)?.map(|binding| binding.sequence);
        Ok::<_, String>((directory.to_owned(), expected))
    })
    .await
    .map_err(|error| format!("Session catalog location could not be read: {error}"))??;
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
    .map_err(|error| format!("Session catalog sources could not be read: {error}"))??;
    let selection = Selection {
        roots_revision,
        sources,
        registry_key: key_for_revision(&session, &directory, expected),
        location,
        session: Some(session),
        revision: expected,
    };
    selection.validate_current(application).await?;
    Ok(selection)
}
