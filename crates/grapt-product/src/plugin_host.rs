//! Application-backed plugin host callbacks, layered above both `application`
//! and `plugin_runtime`.

mod command;
mod generate;
mod host;
mod integration;
mod websearch;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use grapt_api::wire::ApplicationPort as _;
use grapt_plugin::{
    CallAuthority, HostOperation, PluginGenerationId, PluginHost, PluginHostContext,
};
use grapt_runtime::SessionPorts;
use grapt_session::SessionSeed;
use grapt_types::DeterministicAuthorities;
use serde_json::{json, Value};

use crate::application::{model_inventory, selection, ServerApplication};
#[cfg(test)]
use crate::plugin_runtime::WebSearchProvider;
use crate::plugin_runtime::{
    CallbackCheckError, IntegrationMethod, OnCallbackFailure, PluginHostBinding,
    PluginRuntimeError, WebSearchRegistry,
};

/// Construct a weak application binding for [`crate::plugin_runtime::PluginRuntime::bind`].
pub(crate) fn binding(application: &Arc<ServerApplication>) -> Arc<dyn PluginHostBinding> {
    Arc::new(ApplicationBinding {
        application: Arc::downgrade(application),
    })
}

#[derive(Debug)]
struct ApplicationBinding {
    application: Weak<ServerApplication>,
}

impl PluginHostBinding for ApplicationBinding {
    fn host(&self, handle: tokio::runtime::Handle) -> Arc<dyn PluginHost> {
        Arc::new(ProductPluginHost::new(self.application.clone(), handle))
    }

    fn command_draft(&self) -> Result<Value, PluginRuntimeError> {
        let application = self
            .application
            .upgrade()
            .ok_or(PluginRuntimeError::ApplicationUnavailable)?;
        crate::catalogs::command_draft(&application.catalog_snapshot())
            .map_err(PluginRuntimeError::CommandCatalog)
    }
}

/// The product's plugin host: the application it serves, the runtime its
/// callbacks run on, the events plugins subscribe to and integration state.
/// Each domain it serves (`host`, `command`, `generate`, `integration`) adds
/// its own behaviour.
#[derive(Debug)]
pub(crate) struct ProductPluginHost {
    pub(crate) application: Weak<ServerApplication>,
    pub(crate) handle: tokio::runtime::Handle,
    subscriptions: Mutex<BTreeMap<u64, PluginEventSubscription>>,
    next_subscription: Mutex<u64>,
    pub(crate) integration: integration::IntegrationRuntime,
}

#[derive(Debug)]
struct PluginEventSubscription {
    generation: PluginGenerationId,
    process: u64,
    session: grapt_types::SessionId,
    stream: Arc<grapt_api::DogfoodEventSubscription>,
}

impl ProductPluginHost {
    pub(crate) fn new(
        application: Weak<ServerApplication>,
        handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            application,
            handle,
            subscriptions: Mutex::new(BTreeMap::new()),
            next_subscription: Mutex::new(1),
            integration: integration::IntegrationRuntime::default(),
        }
    }

    pub(crate) fn application(&self) -> Result<Arc<ServerApplication>, ApplicationUnavailable> {
        self.application.upgrade().ok_or(ApplicationUnavailable)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("plugin host application is no longer active")]
pub(crate) struct ApplicationUnavailable;
