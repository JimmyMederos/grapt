//! Construct the live execution services and bind them to the application.
mod execution_port;
mod tool_port;

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, Mutex};

use grapt_api::DogfoodEventHub;
use grapt_permission::{PermissionHttpState, ToolPermissionAuthority};
use grapt_platform::{CredentialAuthority, ProviderTargetAuthority};
use grapt_session::inbox::{InboxGateway, InboxGatewayOwner};
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::ClockAuthority;

use crate::application::{
    provider_catalog::CatalogProjection, schemas, session_capabilities, MetricsBound,
    ServerApplication, ServerRefusal,
};
use crate::plugin_runtime as plugins;
use crate::providers::{endpoint::LiveEndpoint, limits::ProductionProviderLimits};
use crate::sandbox_worktree_notices::SandboxWorktreeNotices;
use crate::skills_watch;
use crate::{
    application::tool_seam::ChildSeam,
    execution::{LiveDependencies, LiveExecutor},
    execution_types::ATTEMPT_RECEIPT_BYTES,
    prompt_driver, session_status,
};
use crate::{hooks, permission_view, startup_recovery};
use grapt_extensions::mcp;

pub(crate) enum Mode {
    Persistent { external_host: bool },
    Ephemeral,
}

struct InitializedProductionInbox {
    owner: Arc<InboxGatewayOwner>,
    gateway: InboxGateway,
    readers: Option<grapt_store::gateway::AdmittedReaders>,
    ids: Arc<OsRandomIds>,
    clock: Arc<SystemClock>,
}

impl InitializedProductionInbox {
    fn sandbox_worktree_notices(&self, hub: &Arc<DogfoodEventHub>) -> SandboxWorktreeNotices {
        SandboxWorktreeNotices::new(
            self.gateway.clone(),
            Arc::clone(&self.clock),
            Arc::clone(&self.ids),
            Arc::clone(hub),
        )
    }

    /// Share one configured registry between execution and connection status.
    fn mcp_registry(
        &self,
        directory: Option<&Path>,
        external_host: bool,
        hub: &Arc<DogfoodEventHub>,
    ) -> Result<Arc<mcp::McpRegistry>, ServerRefusal> {
        mcp::registry_with_forms(
            directory,
            self.gateway.clone(),
            Arc::clone(&self.ids),
            Arc::clone(&self.clock),
            crate::mcp_events::HubEvents::location(Arc::clone(hub)),
        )
        .map(|mut registry| {
            if directory.is_some() && !external_host {
                registry.stateengine_resolver =
                    crate::connections::STATEENGINE_RESOLVER.get().copied();
            }
            Arc::new(registry)
        })
        .map_err(|error| ServerRefusal::Mcp(Box::new(error)))
    }
}

/// Settle what process loss left open before the server admits any work.
fn recover_at_startup(
    service_root: &Path,
    store: &mut grapt_store::EventStore,
    ids: &Arc<OsRandomIds>,
    clock: &Arc<SystemClock>,
) -> Result<(), ServerRefusal> {
    let receipt_bytes = NonZeroU32::new(ATTEMPT_RECEIPT_BYTES)
        .ok_or_else(|| ServerRefusal::Compose("attempt receipt bound is zero".to_owned()))?;
    startup_recovery::recover(service_root, store, ids, clock, receipt_bytes)
        .map_err(|error| ServerRefusal::StartupRecovery(Box::new(error)))
}

fn initialize_production_inbox(
    service_root: &Path,
    mut store: grapt_store::EventStore,
    ephemeral: bool,
) -> Result<InitializedProductionInbox, ServerRefusal> {
    #[cfg(feature = "loopback-provider-testkit")]
    if !ephemeral {
        crate::fixture_seam::observe_startup_commits(service_root, &mut store)
            .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    }
    let _ = ephemeral;
    schemas::install_fresh(&mut store)
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    grapt_session::instruction::InstructionService::ensure_tables(&mut store)
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    grapt_store::form::FormService::initialize(&mut store)
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    grapt_store::shell_schema::initialize(&mut store)
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    PermissionHttpState::initialize(&mut store)
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    let ids =
        Arc::new(OsRandomIds::seed().map_err(|error| ServerRefusal::Compose(error.to_string()))?);
    let clock = Arc::new(SystemClock);
    recover_at_startup(service_root, &mut store, &ids, &clock)?;
    let owner = InboxGatewayOwner::start(store, grapt_store::gateway::GatewayConfig::default())
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    let gateway = owner.handle();
    // Application reads pass the gateway's admission, so `close` fences them.
    let readers = gateway.admitted_readers();
    Ok(InitializedProductionInbox {
        owner: Arc::new(owner),
        gateway,
        readers,
        ids,
        clock,
    })
}

/// The configured providers an application runs on.
pub(crate) struct ProviderWiring {
    pub(crate) targets: ProviderTargetAuthority,
    pub(crate) credential: CredentialAuthority,
    pub(crate) secondary_credentials: grapt_platform::SecondaryAccounts,
    pub(crate) histories: crate::providers::generation::RenewalHistories,
    pub(crate) endpoint: LiveEndpoint,
    pub(crate) limits: ProductionProviderLimits,
}

pub(crate) fn open(
    service_root: &Path,
    store: grapt_store::EventStore,
    wiring: ProviderWiring,
    hub: Arc<DogfoodEventHub>,
    plugins: Arc<plugins::PluginRuntime>,
    mode: Mode,
) -> Result<(Arc<ServerApplication>, prompt_driver::PromptDriver), ServerRefusal> {
    let (ephemeral, external_host) = match mode {
        Mode::Persistent { external_host } => (false, external_host),
        Mode::Ephemeral => (true, false),
    };
    let initialized = initialize_production_inbox(service_root, store, ephemeral)?;
    let mcp =
        initialized.mcp_registry((!ephemeral).then_some(service_root), external_host, &hub)?;
    let sandbox_worktree_notices = initialized.sandbox_worktree_notices(&hub);
    let InitializedProductionInbox {
        owner,
        gateway,
        readers,
        ids,
        clock,
        ..
    } = initialized;
    let catalog = CatalogProjection::production(
        service_root,
        &wiring.targets,
        &wiring.credential,
        &wiring.secondary_credentials,
    )
    .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    let tool_permissions = Arc::new(ToolPermissionAuthority::default());
    let permissions = Arc::new(Mutex::new(PermissionHttpState::default()));
    let session_capabilities = Arc::new(Mutex::new(
        session_capabilities::SessionCapabilities::default(),
    ));
    let child_seam = ChildSeam::new();
    let wake_slots = Arc::new(grapt_engine::wake_custody::WakeSlots::default());
    let status = session_status::SessionStatusEmitter::journaled(&ids, &clock, &hub, &gateway);
    let parked_shells = status.parked_shells();
    let executor = open_live_executor(
        service_root,
        ephemeral,
        LiveDependencies {
            catalog: Arc::clone(&catalog),
            wake_slots: Arc::clone(&wake_slots),
            gateway: gateway.clone(),
            ids: Arc::clone(&ids),
            clock: Arc::clone(&clock),
            hub: Arc::clone(&hub),
            status,
            permissions: Arc::clone(&permissions),
            tool_permissions: Arc::clone(&tool_permissions),
            mcp: Arc::clone(&mcp),
            plugins: Arc::clone(&plugins),
            session_capabilities: Arc::clone(&session_capabilities),
            child_seam: child_seam.clone(),
        },
        wiring,
    )?;
    let (prompt_mailbox, mut driver) = prompt_driver::PromptDriver::new();
    let (runtime_generation, permission_view) = claim_store(&gateway, &clock)?;
    let session_ends = executor.session_ends();
    driver.attach_terminals(executor.terminals());
    let application = Arc::new(ServerApplication {
        #[cfg(test)]
        _test_provider: Arc::new(std::sync::OnceLock::new()),
        external_host,
        service_root: service_root.to_path_buf(),
        store: crate::application::SessionStoreGateway::new(gateway, owner, readers),
        coordination: crate::application::SessionCoordination::new(
            wake_slots,
            prompt_mailbox,
            runtime_generation,
            parked_shells,
        ),
        hub,
        sandbox_worktree_notices,
        ids,
        clock,
        providers: executor.provider_publication(),
        skills_watch: skills_watch::Watch::new(),
        executor: Arc::new(executor),
        permissions: crate::application::PermissionGovernance::new(
            permissions,
            permission_view,
            tool_permissions,
            session_capabilities,
        ),
        mcp,
        plugins,
        metrics_bound: MetricsBound::PRODUCTION,
    });
    attach_live_hooks(
        &mut driver,
        &application,
        &child_seam,
        session_ends,
        ephemeral,
    );
    Ok((application, driver))
}

/// Claim the store for this process on its writer: a new subagent runtime
/// generation, and the permission view's read projection.
fn claim_store(
    gateway: &InboxGateway,
    clock: &SystemClock,
) -> Result<
    (
        grapt_types::RuntimeGeneration,
        Arc<permission_view::PermissionView>,
    ),
    ServerRefusal,
> {
    let generation = crate::subagent_lifecycle::adopt_runtime(gateway, clock.now().as_millis())
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    let view = permission_view::PermissionView::attach(gateway).map_err(|error| {
        ServerRefusal::Compose(format!("permission view could not attach: {error}"))
    })?;
    Ok((generation, view))
}

fn open_live_executor(
    service_root: &Path,
    ephemeral: bool,
    deps: LiveDependencies,
    wiring: ProviderWiring,
) -> Result<LiveExecutor, ServerRefusal> {
    let open = if ephemeral {
        LiveExecutor::open_ephemeral
    } else {
        LiveExecutor::open
    };
    open(
        service_root,
        deps,
        wiring.targets,
        crate::execution::ProviderSeed {
            credential: wiring.credential,
            secondary_credentials: wiring.secondary_credentials,
            histories: wiring.histories,
            endpoint: wiring.endpoint,
            limits: wiring.limits,
        },
    )
    .map_err(|error| ServerRefusal::Compose(error.to_string()))
}

fn attach_live_hooks(
    driver: &mut prompt_driver::PromptDriver,
    application: &Arc<ServerApplication>,
    child_seam: &ChildSeam,
    session_ends: Arc<hooks::session_end::SessionEnds>,
    ephemeral: bool,
) {
    driver.attach_mcp(application.mcp.clone());
    driver.attach_scan_indexes(application.inbox_gateway());
    // A `Weak`, so the application is not kept alive by the executor it
    // owns. `set` cannot fail here — this is the only writer — and a seam
    // that were somehow left empty refuses the child loudly rather than
    // skipping it.
    let _bound = child_seam.bind(
        Arc::downgrade(application),
        Arc::new(tool_port::LiveToolPort::new(Arc::downgrade(application))),
    );
    driver.attach_notice(application);
    driver.attach_skills(Arc::new(skills_watch::Drive::new(
        application.skills_watch.clone(),
        application.ids.clone(),
        application.clock.clone(),
        application.hub.clone(),
    )));
    driver.attach_application_close_grace(application);
    if !ephemeral {
        application.resume_erasures();
        driver.attach_session_ends(session_ends);
        driver.attach_auto_resume_app(Arc::clone(application));
    }
}

/// The persistent production application, its prompt driver and the plugin
/// runtime bound to it.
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
    crate::product_refusal::ProductRefusal,
> {
    let plugins = crate::plugin_runtime::PluginRuntime::compose(service_root);
    let (application, driver) = open(
        service_root,
        store,
        wiring,
        Arc::clone(&hub),
        Arc::clone(&plugins),
        Mode::Persistent { external_host },
    )
    .map_err(crate::product_refusal::ProductRefusal::application_composition)?;
    plugins.bind(crate::plugin_host::binding(&application))?;
    Ok((application, driver, plugins))
}
