//! Authenticated MCP and integration catalog routes.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use grapt_api::wire::{
    ApplicationFuture, InvalidRequestErrorDto, McpAddRequestDto, McpReplaceRequestDto, NoContent,
    OpenObject, ProjectCurrentLocationQueryDto,
};
use grapt_extensions::mcp::{Declaration, RuntimeChange, RuntimeEdit};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::application::{
    session_catalog::{self, Selection, SessionCatalogError},
    ServerApplication,
};
use crate::connections::{runtime_declaration, McpSnapshot};
use crate::wire_dto::{decode, invalid};

pub(crate) enum Kind {
    McpServers,
    McpInspection,
}

/// Apply the existing plugin transform to the composed connection catalog.
pub(crate) fn integrations(
    application: &ServerApplication,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<grapt_api::wire::IntegrationListResponseDto, InvalidRequestErrorDto> {
    let application = application.clone();
    let plugins = Arc::clone(&application.plugins);
    Box::pin(async move {
        let mut response =
            crate::plugins::integration_catalog::response(&application.catalog_snapshot(), &query)
                .await?;
        let items = response["data"].as_array().cloned().unwrap_or_default();
        let methods = items
            .iter()
            .flat_map(|integration| {
                let id = integration.get("id").cloned().unwrap_or(Value::Null);
                integration["methods"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(move |method| json!({"integrationID":id,"method":method}))
            })
            .collect::<Vec<_>>();
        let transformed = plugins
            .transform_current("integration", json!({"items":items,"methods":methods}))
            .await
            .map_err(invalid)?;
        let transformed_methods = transformed["methods"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut data = transformed["items"]
            .as_array()
            .cloned()
            .ok_or_else(|| invalid("plugin integration transform removed the item list"))?;
        for integration in &mut data {
            let id = integration.get("id");
            integration["methods"] = Value::Array(
                transformed_methods
                    .iter()
                    .filter(|row| row.get("integrationID") == id)
                    .map(|row| row["method"].clone())
                    .collect(),
            );
        }
        response["data"] = Value::Array(data);
        decode(response).map_err(invalid)
    })
}

pub(crate) fn inspect(
    application: &ServerApplication,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<grapt_api::wire::McpInspectionResponseDto, InvalidRequestErrorDto> {
    response(application.clone(), query, Kind::McpInspection)
}

/// Configuration-only MCP catalog for the configuration route: declared
/// names with their document scope and disabled state.
///
/// Unlike [`response`], this never consults the live registry, so a
/// declared server is listed without being started — a preview must report
/// what a write would do without spawning a peer to find out.
pub(crate) fn configuration(
    application: &ServerApplication,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<grapt_api::wire::McpConfigurationListResponseDto, InvalidRequestErrorDto> {
    let application = application.clone();
    Box::pin(async move {
        let selection = session_catalog::select(&application, &query)
            .await
            .map_err(invalid)?;
        let snapshot = McpSnapshot::read(&selection.sources, &selection.location.directory)
            .map_err(invalid)?;
        decode(json!({
            "location": selection.location.wire(),
            "data": snapshot.configuration_rows(),
        }))
        .map_err(invalid)
    })
}

pub(crate) fn reconnect(
    application: ServerApplication,
    server: String,
    query: ProjectCurrentLocationQueryDto,
) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
    Box::pin(async move {
        let selection = session_catalog::select(&application, &query)
            .await
            .map_err(invalid)?;
        let snapshot = McpSnapshot::read(&selection.sources, &selection.location.directory)
            .map_err(invalid)?;
        selection
            .validate_current(&application)
            .await
            .map_err(invalid)?;
        application
            .mcp
            .reconnect(&selection.registry_key, &server, &snapshot.declared)
            .await
            .map_err(invalid)?;
        Ok(NoContent)
    })
}

/// Register one server for the selected Session or folder.
/// Total budget across location discovery and starting newly registered MCP
/// servers, strictly inside the client's 30 s request allowance.
const REGISTER_REQUEST_DEADLINE: Duration = Duration::from_secs(25);

pub(crate) fn add_runtime(
    application: ServerApplication,
    server: String,
    query: ProjectCurrentLocationQueryDto,
    request: McpAddRequestDto,
) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
    Box::pin(async move {
        let end = tokio::time::Instant::now() + REGISTER_REQUEST_DEADLINE;
        let registering = Registering::select(&application, &query).await?;
        let declaration = registering.declaration(&server, request.config().get())?;
        registering
            .commit(&application, RuntimeChange::Add(server, declaration))
            .await?;
        registering.start(&application, end).await
    })
}

/// How long registering a Session's servers waits for the new ones to start,
/// capped by what remains of [`REGISTER_REQUEST_DEADLINE`]. What is still not
/// started then starts at its next use, as it does after any failed start.
const REPLACE_START_WAIT: Duration = Duration::from_secs(20);

/// Make `request` exactly the servers registered for one Session.
pub(crate) fn replace_runtime(
    application: ServerApplication,
    query: ProjectCurrentLocationQueryDto,
    request: McpReplaceRequestDto,
) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
    Box::pin(async move {
        let end = tokio::time::Instant::now() + REGISTER_REQUEST_DEADLINE;
        if query.session().as_present().is_none() {
            return Err(invalid(
                "replacing MCP servers names the session they are for",
            ));
        }
        let registering = Registering::select(&application, &query).await?;
        let mut servers = BTreeMap::new();
        for server in request.servers().get().as_slice() {
            let name = server.name().get().as_str();
            let declaration = registering.declaration(name, server.config().get())?;
            if servers.insert(name.to_owned(), declaration).is_some() {
                return Err(invalid(format!("MCP server {name} is named twice")));
            }
        }
        let withdrawn = servers.is_empty();
        registering
            .commit(&application, RuntimeChange::Replace(servers))
            .await?;
        if withdrawn {
            return Ok(NoContent);
        }
        registering.start(&application, end).await
    })
}

/// One request that registers servers, with everything that may refuse it read
/// before it changes anything: once committed, only the Session's end undoes it.
struct Registering {
    /// Taken before the Session is found, so its deletion at any later point
    /// refuses the commit.
    edit: Option<RuntimeEdit>,
    selection: Selection,
    snapshot: McpSnapshot,
}

impl Registering {
    async fn select(
        application: &ServerApplication,
        query: &ProjectCurrentLocationQueryDto,
    ) -> Result<Self, InvalidRequestErrorDto> {
        let session = query.session().as_present();
        let edit = session.map(|session| application.mcp.begin_edit(session.as_inner()));
        let selection = session_catalog::select(application, query)
            .await
            .map_err(invalid)?;
        let snapshot = McpSnapshot::read(&selection.sources, &selection.location.directory)
            .map_err(invalid)?;
        Ok(Self {
            edit,
            selection,
            snapshot,
        })
    }

    fn declaration(
        &self,
        server: &str,
        config: &OpenObject,
    ) -> Result<Declaration, InvalidRequestErrorDto> {
        let config = serde_json::to_value(config).map_err(invalid)?;
        runtime_declaration(&self.selection.location.directory, server, &config).map_err(invalid)
    }

    async fn commit(
        &self,
        application: &ServerApplication,
        change: RuntimeChange,
    ) -> Result<(), InvalidRequestErrorDto> {
        self.selection
            .validate_current(application)
            .await
            .map_err(invalid)?;
        application
            .mcp
            .change_runtime(&self.selection.runtime_key, self.edit.as_ref(), change)
            .await
            .map_err(invalid)
    }

    /// Start what was registered, and leave nothing running where the Session
    /// no longer looks, however long the start took. A configuration that
    /// changes meanwhile does not undo the registration: the servers are the
    /// Session's under the next one too.
    async fn start(
        &self,
        application: &ServerApplication,
        end: tokio::time::Instant,
    ) -> Result<NoContent, InvalidRequestErrorDto> {
        let (registry, selection) = (&application.mcp, &self.selection);
        let place = (&*selection.runtime_key, &*selection.location.directory);
        let (edit, revision) = (self.edit.as_ref(), selection.roots_revision);
        let starting = self
            .snapshot
            .start_registered(registry, place, edit, revision);
        let wait = end
            .saturating_duration_since(tokio::time::Instant::now())
            .min(REPLACE_START_WAIT);
        // Neither running out of time nor a refusal undoes the registration.
        if !wait.is_zero() {
            let _ = tokio::time::timeout(wait, starting).await;
        }
        let current = selection.validate_current(application).await;
        if matches!(
            current,
            Err(SessionCatalogError::SessionEnded | SessionCatalogError::ConfigChangedWhileReading)
        ) {
            registry.release_location(&selection.runtime_key).await;
        }
        match current {
            Err(ended @ SessionCatalogError::SessionEnded) => Err(invalid(ended)),
            Ok(()) | Err(_) => Ok(NoContent),
        }
    }
}

pub(crate) fn response<T: DeserializeOwned + Send + 'static>(
    application: ServerApplication,
    query: ProjectCurrentLocationQueryDto,
    kind: Kind,
) -> ApplicationFuture<T, InvalidRequestErrorDto> {
    Box::pin(async move {
        let selection = session_catalog::select(&application, &query)
            .await
            .map_err(invalid)?;
        let location = &selection.location;
        let snapshot =
            McpSnapshot::read(&selection.sources, &location.directory).map_err(invalid)?;
        snapshot
            .prepare_roots(
                &application.mcp,
                &selection.registry_key,
                selection.roots_revision,
            )
            .await
            .map_err(invalid)?;
        // The registry retains healthy sessions and retries failed
        // local startups under bounded backoff and one reservation.
        let reading = application.mcp.with_status_at(
            &selection.registry_key,
            &location.directory,
            &snapshot.declared,
            |entries| match kind {
                Kind::McpServers => Ok(Value::Array(snapshot.servers(entries))),
                Kind::McpInspection => snapshot.inspection(entries).map(Value::Array),
            },
        );
        tokio::pin!(reading);
        let data = loop {
            tokio::select! {
                result = &mut reading => break result.map_err(invalid)?,
                () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                    // Dropping this read drops its startup reservation and live
                    // form owner; a stale Session revision cannot accept input.
                    selection.validate_current(&application).await.map_err(invalid)?;
                }
            }
        };
        selection
            .validate_current(&application)
            .await
            .map_err(invalid)?;
        let mut response = json!({"location":location.wire(), "data":data});
        if matches!(kind, Kind::McpInspection) {
            response["subscriptions"] = json!(
                application
                    .mcp
                    .resource_subscriptions(&selection.registry_key, selection.session.as_ref())
                    .await
            );
        }
        decode(response).map_err(invalid)
    })
}
