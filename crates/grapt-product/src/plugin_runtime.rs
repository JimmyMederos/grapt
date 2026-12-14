//! Composition boundary for authority-bound external plugin generations.

mod command;
mod generate;
mod host;
mod integration;
mod materialize;
#[cfg(test)]
mod sources_tests;
mod websearch;
pub(crate) use crate::plugins::callback_chain::{CallbackCheckError, OnCallbackFailure};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};

use grapt_plugin::{
    resolve_declarations, ActivePlugin, BridgeRuntime, CallAuthority, CandidateGeneration,
    ConfigDocument, HostOperation, PluginGeneration, PluginGenerationId, PluginHost,
    PluginHostContext, PluginSupervisor, PluginToolRoute, RuntimeIdentity, RuntimePin,
    DEFAULT_BRIDGE_LIMITS,
};
use grapt_provider::ToolDefinition;
use serde::Deserialize;
use serde_json::{json, Value};

use grapt_api::wire::ApplicationPort as _;

use grapt_runtime::SessionPorts;
use grapt_session::SessionSeed;
use grapt_types::DeterministicAuthorities;

use crate::application::{model_inventory, selection, ServerApplication};
use crate::mcp::{PublishedTools, WithheldTool};
pub(crate) use crate::plugins::authority::{PluginCallScope, SESSION_CALL_OPERATIONS};
use grapt_extensions::{CatalogEnvironment, CatalogSources};
use host::ProductPluginHost;
use materialize::{materialize_commands, materialize_integrations, materialize_websearch, runtime};

/// The plugin declarations one source set resolves to, each under its
/// document's origin.
pub(crate) fn resolve_sources(
    sources: &CatalogSources,
) -> Result<grapt_plugin::ResolvedDeclarations, PluginRuntimeError> {
    let documents = sources
        .documents
        .iter()
        .map(|document| {
            Ok(ConfigDocument {
                directory: document.directory.clone(),
                source: document.source.clone(),
                origin: document.origin,
                value: grapt_extensions::config_json(&document.value)
                    .map_err(PluginRuntimeError::Configuration)?,
            })
        })
        .collect::<Result<Vec<_>, PluginRuntimeError>>()?;
    resolve_declarations(&documents).map_err(PluginRuntimeError::Declarations)
}

/// The blocked declarations a project adds to the service's own `listed`
/// ones: those from documents that are not the user's, each once.
pub(crate) fn project_blocked(
    resolved: &grapt_plugin::ResolvedDeclarations,
    listed: &[Value],
) -> Result<Vec<Value>, PluginRuntimeError> {
    resolved
        .blocked
        .iter()
        .filter(|entry| !grapt_extensions::user_owned(entry.origin))
        .map(|entry| serde_json::to_value(entry).map_err(PluginRuntimeError::Provenance))
        .filter(|entry| entry.as_ref().map_or(true, |entry| !listed.contains(entry)))
        .collect()
}

pub(crate) fn list(
    application: &crate::application::ServerApplication,
    query: grapt_api::wire::ProjectCurrentLocationQueryDto,
) -> grapt_api::wire::ApplicationFuture<
    grapt_api::wire::PluginListResponseDto,
    grapt_api::wire::InvalidRequestErrorDto,
> {
    let catalog = Arc::clone(&application.catalog_snapshot());
    let plugins = Arc::clone(&application.plugins);
    Box::pin(async move {
        plugins
            .refresh()
            .await
            .map_err(crate::application::support::invalid)?;
        let location = crate::locations::resolve(&catalog, &query)
            .await
            .map_err(crate::application::support::invalid)?;
        let mut data = plugins
            .active()
            .into_iter()
            .map(|plugin| {
                json!({
                    "id": plugin.id,
                    "exportedID": plugin.id,
                    "declaredTarget": plugin.target,
                    "origin": plugin.origin,
                    "source": plugin.source,
                    "status": plugin.status,
                    "generation": plugin.generation.value(),
                })
            })
            .collect::<Vec<_>>();
        let project = plugins
            .blocked_at(std::path::Path::new(&location.directory))
            .map_err(crate::application::support::invalid)?;
        data.extend(plugins.blocked().iter().chain(&project).map(|plugin| {
            json!({
                "id": plugin["target"],
                "exportedID": plugin["target"],
                "declaredTarget": plugin["target"],
                "origin": plugin["origin"],
                "source": plugin["source"],
                "status": "blocked",
                "reason": plugin["reason"],
            })
        }));
        crate::application::support::decode(json!({"location": location.wire(), "data": data}))
            .map_err(crate::application::support::invalid)
    })
}

pub(crate) fn catalog_draft(
    application: &crate::application::ServerApplication,
) -> Result<Value, PluginRuntimeError> {
    let providers = crate::application::model_inventory::providers(&application.catalog_snapshot())
        .as_array()
        .cloned()
        .ok_or(PluginRuntimeError::ProviderInventory)?;
    let models = crate::application::model_inventory::models(&application.catalog_snapshot())
        .as_array()
        .cloned()
        .ok_or(PluginRuntimeError::ModelInventory)?;
    let records = providers
        .into_iter()
        .map(|provider| {
            let id = provider.get("id").and_then(Value::as_str);
            let owned = models
                .iter()
                .filter(|model| model.get("providerID").and_then(Value::as_str) == id)
                .cloned()
                .collect::<Vec<_>>();
            json!({"provider":provider,"models":owned})
        })
        .collect::<Vec<_>>();
    let default =
        crate::application::model_inventory::default_model(&application.catalog_snapshot());
    let selected = if default.is_null() {
        Value::Null
    } else {
        json!({
            "providerID":default.get("providerID"),
            "modelID":default.get("id"),
        })
    };
    Ok(json!({"providers":records,"default":selected}))
}

/// Plugin tool names reserved for product-internal host effects.
pub(crate) const RESERVED_TOOL_NAMES: &[&str] = &[crate::tools::INTEGRATION_COMMAND_TOOL];

#[derive(Debug)]
pub(crate) struct PluginRuntime {
    service_root: PathBuf,
    ephemeral: bool,
    state: RwLock<PluginState>,
    refresh: Mutex<()>,
    application: RwLock<Weak<crate::application::ServerApplication>>,
}

#[derive(Debug, Default)]
struct PluginState {
    supervisor: Option<Arc<PluginSupervisor>>,
    generation: Option<Arc<PluginGeneration>>,
    declarations: Vec<grapt_plugin::PluginDeclaration>,
    blocked: Vec<Value>,
    /// Declared plugins the running generation started without.
    skipped: Vec<grapt_plugin::SkippedPlugin>,
    websearch: WebSearchRegistry,
    integrations: IntegrationRegistry,
    commands: CommandRegistry,
}

#[derive(Debug, Clone, Default)]
struct WebSearchRegistry {
    providers: Vec<WebSearchProvider>,
    default: Option<String>,
}

#[derive(Debug, Clone)]
struct WebSearchProvider {
    id: String,
    name: String,
    plugin_id: String,
    callback: u64,
}

#[derive(Debug, Clone, Default)]
struct IntegrationRegistry {
    methods: Vec<IntegrationMethod>,
}

#[derive(Debug, Clone)]
enum IntegrationMethod {
    Key {
        integration_id: String,
    },
    Oauth {
        integration_id: String,
        method_id: String,
        plugin_id: String,
        authorize: u64,
    },
    Command {
        integration_id: String,
        method_id: String,
        command: Vec<String>,
    },
}

#[derive(Debug, Clone, Default)]
struct CommandRegistry {
    commands: BTreeMap<String, CommandDefinition>,
}

#[derive(Debug, Clone)]
struct CommandDefinition {
    template: String,
    agent: Option<String>,
    model: Option<Value>,
}

struct Materialized {
    skipped: Vec<grapt_plugin::SkippedPlugin>,
    websearch: WebSearchRegistry,
    integrations: IntegrationRegistry,
    commands: CommandRegistry,
}

impl PluginRuntime {
    #[cfg(test)]
    pub(crate) fn empty() -> Arc<Self> {
        Arc::new(Self {
            service_root: PathBuf::new(),
            ephemeral: false,
            state: RwLock::new(PluginState::default()),
            refresh: Mutex::new(()),
            application: RwLock::new(Weak::new()),
        })
    }

    pub(crate) fn compose(service_root: &Path) -> Arc<Self> {
        Arc::new(Self {
            service_root: service_root.to_path_buf(),
            ephemeral: false,
            state: RwLock::new(PluginState::default()),
            refresh: Mutex::new(()),
            application: RwLock::new(Weak::new()),
        })
    }

    pub(crate) fn is_ephemeral_runtime(&self) -> bool {
        self.ephemeral
    }

    pub(crate) fn compose_ephemeral(service_root: &Path) -> Arc<Self> {
        Arc::new(Self {
            service_root: service_root.to_path_buf(),
            ephemeral: true,
            state: RwLock::new(PluginState::default()),
            refresh: Mutex::new(()),
            application: RwLock::new(Weak::new()),
        })
    }

    pub(crate) fn bind(
        &self,
        application: &Arc<crate::application::ServerApplication>,
    ) -> Result<(), crate::product_refusal::PluginBindingError> {
        let mut bound = self
            .application
            .write()
            .map_err(|_| crate::product_refusal::PluginBindingError)?;
        *bound = Arc::downgrade(application);
        Ok(())
    }

    /// The profile this runtime serves; its `grapt.jsonc` heads every
    /// reader's sources.
    pub(crate) fn service_root(&self) -> &Path {
        &self.service_root
    }

    fn declarations(&self) -> Result<grapt_plugin::ResolvedDeclarations, PluginRuntimeError> {
        self.declarations_at(&self.service_root)
    }

    /// The declarations the sources of `directory` resolve to.
    fn declarations_at(
        &self,
        directory: &Path,
    ) -> Result<grapt_plugin::ResolvedDeclarations, PluginRuntimeError> {
        let environment = CatalogEnvironment::read(&self.service_root)
            .map_err(PluginRuntimeError::Configuration)?;
        resolve_sources(
            &CatalogSources::read(directory, environment)
                .map_err(PluginRuntimeError::Configuration)?,
        )
    }

    fn state(&self) -> Result<std::sync::RwLockReadGuard<'_, PluginState>, PluginRuntimeError> {
        self.state
            .read()
            .map_err(|_| PluginRuntimeError::StatePoisoned)
    }

    fn supervisor(&self) -> Result<Arc<PluginSupervisor>, PluginRuntimeError> {
        self.state()?
            .supervisor
            .as_ref()
            .map(Arc::clone)
            .ok_or(PluginRuntimeError::GenerationInactive)
    }

    /// Reconcile declarations with the running generation. Refreshes are
    /// serialized; a candidate that fails to start or materialize is retired
    /// and the published predecessor keeps serving unchanged.
    pub(crate) fn refresh_blocking(
        &self,
        handle: tokio::runtime::Handle,
    ) -> Result<bool, PluginRuntimeError> {
        let _serial = self
            .refresh
            .lock()
            .map_err(|_| PluginRuntimeError::RefreshPoisoned)?;
        let resolved = self.declarations()?;
        if self.ephemeral && (!resolved.active.is_empty() || !resolved.blocked.is_empty()) {
            return Err(PluginRuntimeError::Ephemeral);
        }
        let blocked = resolved
            .blocked
            .iter()
            .map(|entry| serde_json::to_value(entry).map_err(PluginRuntimeError::Provenance))
            .collect::<Result<Vec<_>, _>>()?;
        let existing = {
            let state = self.state()?;
            if state.declarations == resolved.active && state.blocked == blocked {
                let healthy = match (&state.supervisor, &state.generation) {
                    (_, None) => resolved.active.is_empty(),
                    (Some(supervisor), Some(generation)) => supervisor
                        .current_is_serviceable(generation.id())
                        .map_err(PluginRuntimeError::Supervisor)?,
                    (None, Some(_)) => false,
                };
                if healthy {
                    return Ok(false);
                }
            }
            state.supervisor.as_ref().map(Arc::clone)
        };
        if resolved.active.is_empty() {
            self.retire_generation(existing.as_ref(), blocked)?;
            return Ok(true);
        }
        let application = self
            .application
            .read()
            .map_err(|_| PluginRuntimeError::BindingPoisoned)?
            .clone();
        let supervisor = match existing {
            Some(supervisor) => supervisor,
            None => self.start_supervisor(&application, handle)?,
        };
        let candidate = supervisor
            .prepare(
                resolved.active.clone(),
                json!({"name":"Grapt", "version":env!("CARGO_PKG_VERSION")}),
            )
            .map_err(PluginRuntimeError::Supervisor)?;
        let materialized = application
            .upgrade()
            .ok_or(PluginRuntimeError::ApplicationUnavailable)
            .and_then(|application| Self::materialize(&candidate, &application));
        let materialized = match materialized {
            Ok(materialized) => materialized,
            Err(error) => {
                let _ = candidate.discard();
                return Err(error);
            }
        };
        let generation = supervisor
            .publish(candidate)
            .map_err(PluginRuntimeError::Supervisor)?;
        let mut state = self
            .state
            .write()
            .map_err(|_| PluginRuntimeError::StatePoisoned)?;
        state.generation = Some(generation);
        state.declarations = resolved.active;
        state.blocked = blocked;
        state.skipped = materialized.skipped;
        state.websearch = materialized.websearch;
        state.integrations = materialized.integrations;
        state.commands = materialized.commands;
        Ok(true)
    }

    /// No plugin is declared: stop the supervisor and publish an empty state.
    fn retire_generation(
        &self,
        existing: Option<&Arc<PluginSupervisor>>,
        blocked: Vec<Value>,
    ) -> Result<(), PluginRuntimeError> {
        if let Some(supervisor) = existing {
            supervisor
                .shutdown()
                .map_err(PluginRuntimeError::Supervisor)?;
        }
        let mut state = self
            .state
            .write()
            .map_err(|_| PluginRuntimeError::StatePoisoned)?;
        state.generation = None;
        state.declarations = Vec::new();
        state.blocked = blocked;
        state.skipped = Vec::new();
        state.websearch = WebSearchRegistry::default();
        state.integrations = IntegrationRegistry::default();
        state.commands = CommandRegistry::default();
        Ok(())
    }

    /// The first declared plugin starts the supervisor every later generation
    /// reuses.
    fn start_supervisor(
        &self,
        application: &Weak<crate::application::ServerApplication>,
        handle: tokio::runtime::Handle,
    ) -> Result<Arc<PluginSupervisor>, PluginRuntimeError> {
        let supervisor = Arc::new(
            PluginSupervisor::with_host(
                runtime(&self.service_root)?,
                DEFAULT_BRIDGE_LIMITS,
                Arc::new(ProductPluginHost::new(application.clone(), handle)),
            )
            .map_err(PluginRuntimeError::Supervisor)?,
        );
        self.state
            .write()
            .map_err(|_| PluginRuntimeError::StatePoisoned)?
            .supervisor = Some(Arc::clone(&supervisor));
        Ok(supervisor)
    }

    fn materialize(
        candidate: &CandidateGeneration,
        application: &crate::application::ServerApplication,
    ) -> Result<Materialized, PluginRuntimeError> {
        Ok(Materialized {
            skipped: candidate.skipped().to_vec(),
            websearch: materialize_websearch(candidate)?,
            integrations: materialize_integrations(candidate)?,
            commands: materialize_commands(
                candidate,
                crate::catalogs::command_draft(&application.catalog_snapshot())
                    .map_err(PluginRuntimeError::CommandCatalog)?,
            )?,
        })
    }

    pub(crate) async fn refresh(self: &Arc<Self>) -> Result<bool, PluginRuntimeError> {
        let runtime = Arc::clone(self);
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || runtime.refresh_blocking(handle))
            .await
            .map_err(PluginRuntimeError::ReloadTask)?
    }

    pub(crate) fn active(&self) -> Vec<ActivePlugin> {
        self.generation()
            .map_or_else(Vec::new, |generation| generation.active())
    }

    /// The plugins a project at `directory` declares and may not run: the
    /// service's own list never sees a Session's project, so a plugin
    /// declared there is reported here instead of silently never loading.
    pub(crate) fn blocked_at(&self, directory: &Path) -> Result<Vec<Value>, PluginRuntimeError> {
        project_blocked(&self.declarations_at(directory)?, &self.blocked())
    }

    /// Declared plugins the running generation started without, each with
    /// its reason.
    pub(crate) fn skipped(&self) -> Vec<grapt_plugin::SkippedPlugin> {
        self.state()
            .map_or_else(|_| Vec::new(), |state| state.skipped.clone())
    }

    pub(crate) fn blocked(&self) -> Vec<Value> {
        self.state()
            .map_or_else(|_| Vec::new(), |state| state.blocked.clone())
    }

    pub(crate) fn generation(&self) -> Option<Arc<PluginGeneration>> {
        self.state()
            .ok()
            .and_then(|state| state.generation.as_ref().map(Arc::clone))
    }

    fn websearch_registry(&self) -> Result<WebSearchRegistry, PluginRuntimeError> {
        self.state().map(|state| state.websearch.clone())
    }

    fn integration_registry(&self) -> Result<IntegrationRegistry, PluginRuntimeError> {
        self.state().map(|state| state.integrations.clone())
    }

    fn command_registry(&self) -> Result<CommandRegistry, PluginRuntimeError> {
        self.state().map(|state| state.commands.clone())
    }

    pub(crate) fn runtime_identity(&self) -> Option<RuntimeIdentity> {
        self.state().ok().and_then(|state| {
            state
                .supervisor
                .as_ref()
                .map(|supervisor| supervisor.runtime_identity().clone())
        })
    }

    pub(crate) fn contribute_tools(
        &self,
        published: &mut PublishedTools,
    ) -> Result<(), PluginRuntimeError> {
        let Some(generation) = self.generation() else {
            return Ok(());
        };
        let mut claimed = published
            .definitions
            .iter()
            .map(|definition| definition.name.clone())
            .collect::<BTreeSet<_>>();
        let mut plugin_claims = BTreeSet::new();
        let mut additions = Vec::new();
        for registration in generation.registrations() {
            for tool in &registration.tools {
                let withheld = WithheldTool {
                    server: format!("plugin:{}", registration.plugin_id),
                    name: tool.name.clone(),
                };
                if crate::tools::BUILTIN_TOOL_NAMES.contains(&tool.name.as_str())
                    || RESERVED_TOOL_NAMES.contains(&tool.name.as_str())
                {
                    published.shadowed.push(withheld);
                    continue;
                }
                if claimed.contains(&tool.name) || !plugin_claims.insert(tool.name.clone()) {
                    published.ambiguous.push(withheld);
                    continue;
                }
                let input_schema = serde_json::to_string(&tool.input_schema)
                    .map_err(PluginRuntimeError::ToolSchema)?;
                additions.push(ToolDefinition {
                    input_format: grapt_provider::ToolInputFormat::Json,
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema,
                });
                claimed.insert(tool.name.clone());
            }
        }
        published.definitions.extend(additions);
        Ok(())
    }

    pub(crate) fn route(
        generation: &PluginGeneration,
        published: &PublishedTools,
        name: &str,
    ) -> Option<PluginToolRoute> {
        if published.routes.contains_key(name)
            || RESERVED_TOOL_NAMES.contains(&name)
            || !published
                .definitions
                .iter()
                .any(|definition| definition.name == name)
        {
            return None;
        }
        generation.registrations().iter().find_map(|registration| {
            registration
                .tools
                .iter()
                .find(|tool| tool.name == name)
                .map(|tool| PluginToolRoute {
                    plugin_id: registration.plugin_id.clone(),
                    callback: tool.callback,
                    generation: generation.id(),
                })
        })
    }

    /// Invoke a plugin tool under a grant scoped to its Session and call.
    pub(crate) async fn invoke(
        &self,
        route: PluginToolRoute,
        input: Value,
        context: Value,
        scope: PluginCallScope,
        call: String,
    ) -> Result<Vec<u8>, PluginRuntimeError> {
        let supervisor = self.supervisor()?;
        tokio::task::spawn_blocking(move || {
            let value = supervisor.invoke(
                route.generation,
                &route.plugin_id,
                route.callback,
                input,
                context,
                CallAuthority::Scoped {
                    scope: Arc::new(scope),
                    call,
                },
            )?;
            serde_json::to_vec(&value).map_err(PluginRuntimeError::ToolOutput)
        })
        .await
        .map_err(PluginRuntimeError::BridgeTask)?
    }

    fn callbacks(generation: &PluginGeneration, domain: &str, name: &str) -> Vec<(String, u64)> {
        generation
            .registrations()
            .iter()
            .flat_map(|registration| {
                registration
                    .callbacks
                    .iter()
                    .filter(move |callback| callback.domain == domain && callback.name == name)
                    .map(move |callback| (registration.plugin_id.clone(), callback.callback))
            })
            .collect()
    }

    pub(crate) async fn apply_callbacks(
        self: &Arc<Self>,
        (generation, domain, name): (&PluginGeneration, &str, &str),
        value: Value,
        authority: CallAuthority,
        on_failure: OnCallbackFailure,
    ) -> Result<Option<Value>, PluginRuntimeError> {
        if Self::callbacks(generation, domain, name).is_empty() {
            return Ok(None);
        }
        let runtime = Arc::clone(self);
        let generation = generation.id();
        let (domain, name) = (domain.to_owned(), name.to_owned());
        tokio::task::spawn_blocking(move || {
            let generation = runtime
                .generation()
                .filter(|current| current.id() == generation)
                .ok_or(PluginRuntimeError::GenerationInactive)?;
            let mut skipped = Vec::new();
            runtime.apply_callbacks_blocking(
                (&generation, &domain, &name),
                value,
                authority,
                (on_failure, &mut skipped),
            )
        })
        .await
        .map_err(PluginRuntimeError::CallbackTask)?
    }

    /// Chain every plugin's `domain.name` callback over `value`. Under
    /// [`OnCallbackFailure::Skip`] a callback that fails is skipped, its plugin
    /// and reason added to `skipped`, and the chain goes on from the value
    /// before it; under [`OnCallbackFailure::Refuse`] the first failure is the
    /// result.
    pub(crate) fn apply_callbacks_blocking(
        &self,
        callbacks: (&PluginGeneration, &str, &str),
        value: Value,
        authority: CallAuthority,
        failures: (OnCallbackFailure, &mut Vec<String>),
    ) -> Result<Option<Value>, PluginRuntimeError> {
        self.apply_checked_callbacks_blocking(callbacks, value, authority, failures, &|_| Ok(()))
    }

    /// The same, where a callback's result must also pass `check`; a result
    /// that does not counts as that callback's failure.
    pub(crate) fn apply_checked_callbacks_blocking(
        &self,
        (generation, domain, name): (&PluginGeneration, &str, &str),
        value: Value,
        authority: CallAuthority,
        failures: (OnCallbackFailure, &mut Vec<String>),
        check: &dyn Fn(&Value) -> Result<(), CallbackCheckError>,
    ) -> Result<Option<Value>, PluginRuntimeError> {
        let callbacks = Self::callbacks(generation, domain, name);
        if callbacks.is_empty() {
            return Ok(None);
        }
        let supervisor = self.supervisor()?;
        Ok(crate::plugins::callback_chain::run(
            callbacks,
            (domain, name),
            value,
            failures,
            check,
            |plugin, callback, value| {
                supervisor.invoke_callback(
                    generation.id(),
                    plugin,
                    callback,
                    value,
                    authority.clone(),
                )
            },
        )?)
    }

    pub(crate) async fn transform_current(
        self: &Arc<Self>,
        domain: &str,
        value: Value,
    ) -> Result<Value, PluginRuntimeError> {
        let Some(generation) = self.generation() else {
            return Ok(value);
        };
        self.apply_callbacks(
            (&generation, domain, "transform"),
            value.clone(),
            CallAuthority::Unscoped,
            OnCallbackFailure::Skip,
        )
        .await
        .map(|transformed| transformed.unwrap_or(value))
    }

    /// Cancel one plugin call; other calls of the same generation continue.
    pub(crate) async fn cancel_call(
        &self,
        generation: PluginGenerationId,
        plugin: String,
        call: String,
    ) -> Result<(), PluginRuntimeError> {
        let supervisor = self.supervisor()?;
        tokio::task::spawn_blocking(move || supervisor.cancel_call(generation, &plugin, &call))
            .await
            .map_err(PluginRuntimeError::CancellationTask)?
            .map(|_| ())
            .map_err(PluginRuntimeError::Supervisor)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PluginRuntimeError {
    #[error("{0}")]
    Declarations(#[from] grapt_plugin::DeclarationError),
    #[error("{0}")]
    Supervisor(#[from] grapt_plugin::PluginError),
    #[error("{0}")]
    Materialize(#[from] materialize::MaterializeError),
    #[error("{0}")]
    BridgeRuntime(#[from] materialize::BridgeRuntimeError),
    #[error("{0}")]
    Callback(#[from] crate::plugins::callback_chain::CallbackError),
    #[error("plugin provenance: {0}")]
    Provenance(#[source] serde_json::Error),
    #[error("plugin tool schema: {0}")]
    ToolSchema(#[source] serde_json::Error),
    #[error("plugin invocation failed: {0}")]
    ToolOutput(#[source] serde_json::Error),
    #[error("plugin reload task was lost: {0}")]
    ReloadTask(#[source] tokio::task::JoinError),
    #[error("plugin bridge task was lost: {0}")]
    BridgeTask(#[source] tokio::task::JoinError),
    #[error("plugin callback task was lost: {0}")]
    CallbackTask(#[source] tokio::task::JoinError),
    #[error("plugin cancellation task was lost: {0}")]
    CancellationTask(#[source] tokio::task::JoinError),
    #[error("{0}")]
    Configuration(grapt_extensions::CatalogError),
    #[error("{0}")]
    CommandCatalog(#[source] crate::plugins::claude::CatalogError),
    #[error("provider inventory is malformed")]
    ProviderInventory,
    #[error("model inventory is malformed")]
    ModelInventory,
    #[error("plugin application binding is poisoned")]
    BindingPoisoned,
    #[error("plugin runtime state is poisoned")]
    StatePoisoned,
    #[error("plugin generation is no longer active")]
    GenerationInactive,
    #[error("plugin refresh is poisoned")]
    RefreshPoisoned,
    #[error("ephemeral runs do not support configured plugins")]
    Ephemeral,
    #[error("plugin application is unavailable")]
    ApplicationUnavailable,
}
