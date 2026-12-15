//! Read-only integration rows shared by product routes and plugins.
use std::path::Path;

use grapt_api::wire::{InvalidRequestErrorDto, ProjectCurrentLocationQueryDto};
use grapt_connections::store::{Connections, Store};
use serde_json::{json, Value};

use crate::application::provider_catalog::CatalogProjection;
use crate::locations;
use crate::wire_dto::{decode, invalid};

pub(crate) async fn response(
    catalog: &CatalogProjection,
    query: &ProjectCurrentLocationQueryDto,
) -> Result<Value, InvalidRequestErrorDto> {
    let location = locations::resolve(catalog, query).await.map_err(invalid)?;
    let data = match Store::read_snapshot(Path::new(&catalog.directory)).map_err(invalid)? {
        Some(records) => rows(
            &records,
            catalog
                .credential_record
                .as_deref()
                .map(|id| (catalog.provider.as_str(), id)),
        )
        .map_err(invalid)?,
        None => match &catalog.credential_record {
            None => json!([]),
            Some(record) => {
                json!([{"id":catalog.provider,"name":catalog.provider,"methods":[],
                    "connections":[{"type":"credential","id":record,"label":"Configured product credential"}]}])
            }
        },
    };
    decode(json!({"location":location.wire(), "data":data})).map_err(invalid)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum IntegrationCatalogError {
    #[error("{0}")]
    Catalog(#[from] grapt_connections::catalog::CatalogError),
    #[error("invalid OpenAI authentication methods")]
    InvalidOpenAiMethods,
    #[error("invalid OpenRouter authentication methods")]
    InvalidOpenRouterMethods,
    #[error("invalid integration projection")]
    InvalidProjection,
}

pub(crate) fn rows(
    records: &Connections,
    legacy: Option<(&str, &str)>,
) -> Result<Value, IntegrationCatalogError> {
    let mut rows = std::collections::BTreeMap::new();
    for integration in grapt_connections::catalog::integrations()? {
        let mut methods = Vec::new();
        if let Some(provider) = integration.key {
            methods.push(if provider.family().is_vertex() {
                json!({"type":"key","label":"Service-account JSON"})
            } else {
                json!({"type":"key"})
            });
            let names: Vec<_> = provider
                .environment_names()?
                .into_iter()
                .filter(|name| std::env::var_os(name).is_some())
                .collect();
            if !names.is_empty() {
                methods.push(json!({"type":"env","names":names}));
            }
        }
        rows.insert(
            integration.id.to_owned(),
            json!({"id":integration.id,"name":integration.name,
            "methods":methods,"connections":[]}),
        );
    }
    if let Some(openai) = rows.get_mut("openai") {
        openai["methods"]
            .as_array_mut()
            .ok_or(IntegrationCatalogError::InvalidOpenAiMethods)?
            .push(json!({"type":"oauth","id":"chatgpt-device","label":"ChatGPT (device code)"}));
        openai["methods"]
            .as_array_mut()
            .ok_or(IntegrationCatalogError::InvalidOpenAiMethods)?
            .insert(
                0,
                json!({"type":"oauth","id":"chatgpt-browser","label":"ChatGPT (browser)"}),
            );
    }
    // OpenRouter's browser sign-in mints an ordinary API key for this account.
    if let Some(openrouter) = rows.get_mut("openrouter") {
        openrouter["methods"]
            .as_array_mut()
            .ok_or(IntegrationCatalogError::InvalidOpenRouterMethods)?
            .insert(
                0,
                json!({"type":"oauth","id":"openrouter-browser","label":"OpenRouter (browser)"}),
            );
    }
    for record in &records.connections {
        let id = record.catalog_provider.as_str();
        let row = rows
            .entry(id.into())
            .or_insert_with(|| json!({"id":id,"name":id,"methods":[],"connections":[]}));
        let credential_id = legacy
            .filter(|(provider, _)| {
                *provider == record.id.as_str()
                    && record.credential_format
                        == grapt_connections::store::CredentialFormat::LegacyFile
            })
            .map(|(_, id)| id.to_owned())
            .unwrap_or_else(|| format!("cred_{}", record.id.as_str()));
        let connection = match &record.method {
            grapt_connections::store::AuthMethod::Env { name } => {
                json!({"type":"env","name":name})
            }
            _ => json!({"type":"credential","id":credential_id,"label":record.label}),
        };
        row["connections"]
            .as_array_mut()
            .ok_or(IntegrationCatalogError::InvalidProjection)?
            .push(connection);
    }
    let mut rows: Vec<_> = rows.into_values().collect();
    rows.sort_by_cached_key(|row| row["name"].as_str().unwrap_or_default().to_lowercase());
    Ok(Value::Array(rows))
}
