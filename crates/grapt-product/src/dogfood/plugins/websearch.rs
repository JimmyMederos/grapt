//! Plugin web-search operations over the oracle-compatible selection and the
//! provider callbacks each plugin registered.

use grapt_types::{ClockAuthority as _, IdAuthority as _};

use super::*;
use crate::plugins::authority::Authorized;

const MAX_QUERY_BYTES: usize = 16 * 1024;

impl ProductPluginHost {
    pub(super) fn websearch(
        &self,
        operation: Operation,
        application: &Arc<super::ServerApplication>,
        authorized: &Authorized<'_>,
        payload: &Value,
    ) -> Result<Value, WebsearchError> {
        let registry = application.plugins.websearch_registry()?;
        match operation {
            Operation::Providers => Ok(Self::located(
                application,
                Value::Array(
                    registry
                        .providers
                        .iter()
                        .map(|provider| json!({"id":provider.id,"name":provider.name}))
                        .collect(),
                ),
            )),
            Operation::GetSelection => Ok(Self::located(
                application,
                selection(application, registry)?,
            )),
            Operation::SetSelection => {
                let requested = payload.get("payload").unwrap_or(payload).clone();
                let now_ms = application.clock.now().as_millis();
                let value = application
                    .inbox_gateway()
                    .exclusive_blocking(move |inbox| {
                        put_selection(inbox.store_mut(), &registry, &requested, now_ms)?;
                        selected(inbox.store(), &registry)
                    })
                    .map_err(WebsearchError::Gateway)?;
                publish_updated(application)?;
                Ok(Self::located(application, value?))
            }
            Operation::Query => {
                let call = authorized.call()?;
                let query = payload
                    .get("query")
                    .and_then(Value::as_str)
                    .filter(|query| !query.is_empty() && query.len() <= MAX_QUERY_BYTES)
                    .ok_or(WebsearchError::QueryBound)?;
                let selected = match payload.get("providerID").and_then(Value::as_str) {
                    Some(provider) => provider.to_owned(),
                    None => selection(application, registry.clone())?
                        .get("providerID")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .ok_or(WebsearchError::Disabled)?,
                };
                let provider = registry
                    .providers
                    .iter()
                    .find(|provider| provider.id == selected)
                    .ok_or_else(|| WebsearchError::Unavailable(selected.clone()))?;
                let generation = application
                    .plugins
                    .generation()
                    .ok_or(WebsearchError::InactiveGeneration)?;
                let results = application
                    .plugins
                    .supervisor()?
                    .invoke_callback(
                        generation.id(),
                        &provider.plugin_id,
                        provider.callback,
                        json!({"query": query}),
                        CallAuthority::Inherit {
                            parent: call.grant.clone(),
                            call: format!("websearch:{}", call.grant.id()),
                        },
                    )
                    .map_err(WebsearchError::Callback)?;
                if !results.is_array() {
                    return Err(WebsearchError::MalformedResults(provider.id.clone()));
                }
                Ok(json!({"providerID": provider.id, "results": results}))
            }
            Operation::Reload => Ok(Value::Null),
        }
    }
}

fn selection(
    application: &super::ServerApplication,
    registry: WebSearchRegistry,
) -> Result<Value, WebsearchError> {
    application
        .inbox_gateway()
        .exclusive_blocking(move |inbox| selected(inbox.store(), &registry))
        .map_err(WebsearchError::Gateway)?
}

fn selected(
    store: &grapt_store::EventStore,
    registry: &WebSearchRegistry,
) -> Result<Value, WebsearchError> {
    use grapt_store::plugin_compatibility::WebsearchProviderSelection;
    let provider = match store
        .websearch_provider_selection()
        .map_err(WebsearchError::Store)?
    {
        Some(WebsearchProviderSelection::Disabled) => None,
        Some(WebsearchProviderSelection::Provider(provider)) => Some(provider),
        None => registry.default.clone(),
    };
    Ok(match provider {
        Some(provider_id) => json!({"status":"enabled","providerID":provider_id}),
        None => json!({"status":"disabled"}),
    })
}

fn put_selection(
    store: &mut grapt_store::EventStore,
    registry: &WebSearchRegistry,
    requested: &Value,
    now_ms: i64,
) -> Result<(), WebsearchError> {
    match requested.get("status").and_then(Value::as_str) {
        Some("disabled") => store
            .disable_websearch_provider_selection(now_ms)
            .map_err(WebsearchError::Store),
        Some("enabled") => {
            let provider_id = requested
                .get("providerID")
                .and_then(Value::as_str)
                .ok_or(WebsearchError::MissingProvider)?;
            if !registry
                .providers
                .iter()
                .any(|provider| provider.id == provider_id)
            {
                return Err(WebsearchError::Unavailable(provider_id.to_owned()));
            }
            store
                .put_websearch_provider_selection(provider_id, now_ms)
                .map_err(WebsearchError::Store)
        }
        _ => Err(WebsearchError::InvalidStatus),
    }
}

fn publish_updated(application: &super::ServerApplication) -> Result<(), WebsearchError> {
    let id = grapt_api::wire::WireId::parse(format!("evt_{}", application.ids.mint().as_str()))
        .ok_or(WebsearchError::EventId)?;
    let created = grapt_api::wire::FiniteF64::try_new(application.clock.now().as_millis() as f64)
        .map_err(WebsearchError::EventTime)?;
    application
        .hub
        .publish(&grapt_api::wire::DogfoodEvent::WebSearchUpdated(
            grapt_api::wire::LiveEvent::new(
                id,
                created,
                grapt_api::wire::WebSearchUpdatedData::default(),
            ),
        ))
        .map(|_| ())
        .map_err(WebsearchError::Event)
}

pub(super) enum Operation {
    Providers,
    GetSelection,
    SetSelection,
    Query,
    Reload,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum WebsearchError {
    #[error("{0}")]
    Authority(#[from] crate::plugins::authority::AuthorityError),
    #[error("{0}")]
    Runtime(#[from] PluginRuntimeError),
    #[error("{0}")]
    Callback(#[from] grapt_plugin::PluginError),
    #[error("{0}")]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error("{0}")]
    Store(#[from] grapt_store::write::WriteError),
    #[error("{0}")]
    Event(#[from] grapt_api::SseError),
    #[error("{0}")]
    EventTime(&'static str),
    #[error("websearch provider is unavailable: {0}")]
    Unavailable(String),
    #[error("websearch query must contain 1..={MAX_QUERY_BYTES} UTF-8 bytes")]
    QueryBound,
    #[error("websearch provider {0} returned a malformed result list")]
    MalformedResults(String),
    #[error("websearch is disabled")]
    Disabled,
    #[error("plugin generation is no longer active")]
    InactiveGeneration,
    #[error("websearch selection requires providerID")]
    MissingProvider,
    #[error("websearch selection status is invalid")]
    InvalidStatus,
    #[error("websearch update event identity is invalid")]
    EventId,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_websearch_disable_survives_reopen_and_suppresses_default(
    ) -> Result<(), Box<dyn std::error::Error>> {
        struct Profile(std::path::PathBuf);
        impl Drop for Profile {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let path = std::env::temp_dir().join(format!(
            "grapt-websearch-disable-{}",
            grapt_store::OsRandomIds::seed()?.instance()
        ));
        std::fs::create_dir(&path)?;
        let profile = Profile(path);
        let database = profile.0.join("store.db");
        let registry = WebSearchRegistry {
            default: Some("default-search".to_owned()),
            providers: vec![WebSearchProvider {
                id: "chosen-search".to_owned(),
                name: "Chosen search".to_owned(),
                plugin_id: "fixture-search".to_owned(),
                callback: 1,
            }],
        };
        {
            let mut store = grapt_store::EventStore::open(&database, "websearch-disable-test")?;
            assert_eq!(
                selected(&store, &registry)?,
                json!({"status":"enabled","providerID":"default-search"})
            );
            put_selection(&mut store, &registry, &json!({"status":"disabled"}), 1)?;
            assert_eq!(selected(&store, &registry)?, json!({"status":"disabled"}));
        }
        let mut store = grapt_store::EventStore::open(&database, "websearch-disable-test")?;
        assert_eq!(selected(&store, &registry)?, json!({"status":"disabled"}));
        put_selection(
            &mut store,
            &registry,
            &json!({"status":"enabled","providerID":"chosen-search"}),
            2,
        )?;
        assert_eq!(
            selected(&store, &registry)?,
            json!({"status":"enabled","providerID":"chosen-search"})
        );
        put_selection(&mut store, &registry, &json!({"status":"disabled"}), 3)?;
        assert!(put_selection(
            &mut store,
            &registry,
            &json!({"status":"enabled","providerID":"unregistered"}),
            4
        )
        .is_err());
        assert!(put_selection(&mut store, &registry, &json!({"status":"other"}), 4).is_err());
        assert_eq!(selected(&store, &registry)?, json!({"status":"disabled"}));
        store.clear_websearch_provider_selection()?;
        assert_eq!(
            selected(&store, &registry)?,
            json!({"status":"enabled","providerID":"default-search"})
        );
        drop(store);
        Ok(())
    }
}
