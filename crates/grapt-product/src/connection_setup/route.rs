//! Authenticated MCP and integration catalog routes.
use std::sync::Arc;

use grapt_api::wire::{
    ApplicationFuture, InvalidRequestErrorDto, McpAddRequestDto, NoContent,
    ProjectCurrentLocationQueryDto,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::application::{
    session_catalog::{self, SessionCatalogError},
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

pub(crate) fn add_runtime(
    application: ServerApplication,
    server: String,
    query: ProjectCurrentLocationQueryDto,
    request: McpAddRequestDto,
) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
    let registry = Arc::clone(&application.mcp);
    Box::pin(async move {
        let selection = session_catalog::select(&application, &query)
            .await
            .map_err(invalid)?;
        let location = &selection.location;
        let config = serde_json::to_value(request.config().get()).map_err(invalid)?;
        let declaration =
            runtime_declaration(&location.directory, &server, &config).map_err(invalid)?;
        let snapshot =
            McpSnapshot::read(&selection.sources, &location.directory).map_err(invalid)?;
        registry
            .register_runtime(&selection.runtime_key, server, declaration)
            .await
            .map_err(invalid)?;
        snapshot
            .prepare_roots(&registry, &selection.runtime_key, selection.roots_revision)
            .await
            .map_err(invalid)?;
        registry
            .with_status_at(
                &selection.runtime_key,
                &location.directory,
                &snapshot.declared,
                |_| (),
            )
            .await;
        if let Err(refusal) = selection.validate_current(&application).await {
            // Deleted while its server started: nothing else would end it.
            if let (SessionCatalogError::SessionEnded, Some(session)) =
                (&refusal, &selection.session)
            {
                registry.end_runtime_servers(session).await;
            }
            return Err(invalid(refusal));
        }
        Ok(NoContent)
    })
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
