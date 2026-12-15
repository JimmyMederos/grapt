//! Compose the live execution application and its HTTP integration owners.

use std::path::Path;
use std::sync::Arc;

use crate::assembly::ProviderWiring;
use crate::product_refusal::ProductRefusal;
use crate::server_composition::ServerComposition;

/// Whether the service runs standalone or behind an external host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostMode {
    Standalone,
    External,
}

pub(crate) fn production_composition(
    service_root: &Path,
    store: grapt_store::EventStore,
    wiring: ProviderWiring,
    close_grace: std::time::Duration,
    host_mode: HostMode,
    runtime: &tokio::runtime::Handle,
) -> Result<ServerComposition, ProductRefusal> {
    let hub = crate::application::event_hub_with_grace(close_grace)
        .map_err(|error| ProductRefusal::Compose(error.to_string()))?;
    crate::stream_diagnostics::install(&hub, service_root);
    let limits = wiring.limits;
    let (application, driver, _plugins) = crate::assembly::open_production_application(
        service_root,
        store,
        wiring,
        Arc::clone(&hub),
        matches!(host_mode, HostMode::External),
    )?;
    let capture = Arc::clone(&application);
    let mut composition =
        ServerComposition::ready(application.clone(), capture, Arc::clone(&hub), Some(driver));
    composition.installer = Some(Arc::new(crate::plugin_install::Installer::new(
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
