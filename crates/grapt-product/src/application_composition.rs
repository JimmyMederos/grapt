//! Compose the live execution application and its HTTP integration owners.

use std::path::Path;
use std::sync::Arc;

use crate::application::ServerApplication;
use crate::assembly::ProviderWiring;
use crate::compose::HostMode;
use crate::product_refusal::ProductRefusal;
use crate::server_composition::ServerComposition;

pub(crate) fn production_composition(
    service_root: &Path,
    store: grapt_store::EventStore,
    wiring: ProviderWiring,
    close_grace: std::time::Duration,
    host_mode: HostMode,
    runtime: &tokio::runtime::Handle,
) -> Result<ServerComposition, ProductRefusal> {
    let hub =
        crate::application::event_hub_with_grace(close_grace).map_err(ProductRefusal::Compose)?;
    crate::stream_diagnostics::install(&hub, service_root);
    let limits = wiring.limits;
    let (application, driver, _plugins) = open_production_application(
        service_root,
        store,
        wiring,
        Arc::clone(&hub),
        matches!(host_mode, HostMode::External),
    )?;
    let capture = Arc::clone(&application);
    let mut composition =
        ServerComposition::ready(application.clone(), capture, Arc::clone(&hub), Some(driver));
    composition.installer = Some(Arc::new(crate::plugins::claude::Installer::new(
        service_root,
    )));
    let integrations = crate::connection_setup::ConnectionSetup::configured(
        service_root,
        application,
        Arc::clone(&composition.ports),
        hub,
        limits,
        matches!(host_mode, HostMode::External),
    );
    integrations.start_catalog_refresh(runtime);
    integrations.start_chatgpt_discovery_refresh(runtime);
    composition.integrations = Some(integrations);
    Ok(composition)
}

pub(crate) fn open_production_application(
    service_root: &Path,
    store: grapt_store::EventStore,
    wiring: ProviderWiring,
    hub: Arc<grapt_api::DogfoodEventHub>,
    external_host: bool,
) -> Result<
    (
        Arc<ServerApplication>,
        crate::prompt_driver::PromptDriver,
        Arc<crate::plugin_runtime::PluginRuntime>,
    ),
    ProductRefusal,
> {
    let plugins = crate::plugin_runtime::PluginRuntime::compose(service_root);
    let (application, driver) = crate::assembly::open(
        service_root,
        store,
        wiring,
        Arc::clone(&hub),
        Arc::clone(&plugins),
        crate::assembly::Mode::Persistent { external_host },
    )
    .map_err(ProductRefusal::application_composition)?;
    plugins.bind(&application)?;
    Ok((application, driver, plugins))
}
