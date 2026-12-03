//! Construct the live execution services and bind them to the application.
mod execution_port;

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, Mutex};

use grapt_api::DogfoodEventHub;
use grapt_inbox::{InboxGateway, InboxGatewayOwner};
use grapt_permission::{PermissionHttpState, ToolPermissionAuthority};
use grapt_platform::{CredentialAuthority, ProviderTargetAuthority};
use grapt_store::{OsRandomIds, SystemClock};
use grapt_types::ClockAuthority;

#[cfg(feature = "loopback-provider-testkit")]
use super::startup_fixture;
use super::{
    carry,
    execution::{LiveDependencies, LiveExecutor},
    execution_types::ATTEMPT_RECEIPT_BYTES,
    hooks, launch_mode, lifecycle, mcp, native_mail, permission_view, plugins, prompt_driver,
    provider_catalog::CatalogProjection,
    provider_endpoint::LiveEndpoint,
    provider_limits::ProductionProviderLimits,
    sandbox_worktree_notices::SandboxWorktreeNotices,
    schemas, session_capabilities, session_status, skills_watch, startup_recovery, subagent,
    wake_custody, MetricsBound, ServerApplication, ServerRefusal,
};

pub(crate) enum Mode {
    Persistent { external_host: bool },
    Ephemeral,
}

#[allow(
    missing_debug_implementations,
    reason = "the application owns the seeded production identity adapter"
)]
struct InitializedProductionInbox {
    owner: Arc<InboxGatewayOwner>,
    gateway: InboxGateway,
    readers: Option<grapt_store::read_pool::ReadPool>,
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
        hub: &Arc<DogfoodEventHub>,
    ) -> Result<Arc<mcp::McpRegistry>, ServerRefusal> {
        mcp::registry_with_forms(
            directory,
            self.gateway.clone(),
            Arc::clone(&self.ids),
            Arc::clone(&self.clock),
            Arc::clone(hub),
        )
        .map(Arc::new)
        .map_err(ServerRefusal::Compose)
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
        .map_err(ServerRefusal::Compose)
}

fn initialize_production_inbox(
    service_root: &Path,
    mut store: grapt_store::EventStore,
    ephemeral: bool,
) -> Result<InitializedProductionInbox, ServerRefusal> {
    #[cfg(feature = "loopback-provider-testkit")]
    if !ephemeral {
        startup_fixture::observe(service_root, &mut store).map_err(ServerRefusal::Compose)?;
    }
    let _ = ephemeral;
    schemas::install_fresh(&mut store).map_err(ServerRefusal::Compose)?;
    grapt_instruction::InstructionService::ensure_tables(&mut store)
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    grapt_form::FormService::initialize(&mut store)
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    grapt_shell::schema::initialize(&mut store)
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    PermissionHttpState::initialize(&mut store)
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    let ids =
        Arc::new(OsRandomIds::seed().map_err(|error| ServerRefusal::Compose(error.to_string()))?);
    let clock = Arc::new(SystemClock);
    recover_at_startup(service_root, &mut store, &ids, &clock)?;
    let readers = store
        .read_pool()
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    let owner = InboxGatewayOwner::start(store, grapt_store::gateway::GatewayConfig::default())
        .map_err(|error| ServerRefusal::Compose(error.to_string()))?;
    let gateway = owner.handle();
    Ok(InitializedProductionInbox {
        owner: Arc::new(owner),
        gateway,
        readers,
        ids,
        clock,
    })
}

fn build_native_mail_owners(
    gateway: &InboxGateway,
    session_capabilities: &Arc<Mutex<session_capabilities::SessionCapabilities>>,
    ids: &Arc<OsRandomIds>,
    clock: &Arc<SystemClock>,
    hub: &Arc<DogfoodEventHub>,
    service_root: &Path,
    external_host: bool,
) -> Arc<native_mail::custody::NativeMailOwners> {
    if external_host {
        native_mail::custody::NativeMailOwners::with_external_host(
            gateway.clone(),
            session_capabilities.clone(),
            ids.clone(),
            clock.clone(),
            hub.clone(),
            service_root,
            true,
        )
    } else {
        native_mail::custody::NativeMailOwners::new(
            gateway.clone(),
            session_capabilities.clone(),
            ids.clone(),
            clock.clone(),
            hub.clone(),
            service_root,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn open(
    service_root: &Path,
    store: grapt_store::EventStore,
    targets: ProviderTargetAuthority,
    credential: CredentialAuthority,
    secondary_credentials: Vec<(grapt_types::ProviderId, CredentialAuthority)>,
    endpoint: LiveEndpoint,
    limits: ProductionProviderLimits,
    hub: Arc<DogfoodEventHub>,
    plugins: Arc<plugins::PluginRuntime>,
    mode: Mode,
) -> Result<(Arc<ServerApplication>, prompt_driver::PromptDriver), ServerRefusal> {
    let (ephemeral, external_host) = match mode {
        Mode::Persistent { external_host } => (false, external_host),
        Mode::Ephemeral => (true, false),
    };
    let initialized = initialize_production_inbox(service_root, store, ephemeral)?;
    let mcp = initialized.mcp_registry((!ephemeral).then_some(service_root), &hub)?;
    let sandbox_worktree_notices = initialized.sandbox_worktree_notices(&hub);
    let InitializedProductionInbox {
        owner,
        gateway,
        readers,
        ids,
        clock,
        ..
    } = initialized;
    let catalog = CatalogProjection::production(service_root, &targets, &credential)
        .map_err(ServerRefusal::Compose)?;
    let tool_permissions = Arc::new(ToolPermissionAuthority::default());
    let permissions = Arc::new(Mutex::new(PermissionHttpState::default()));
    let session_capabilities = Arc::new(Mutex::new(
        session_capabilities::SessionCapabilities::default(),
    ));
    let native_mail = build_native_mail_owners(
        &gateway,
        &session_capabilities,
        &ids,
        &clock,
        &hub,
        service_root,
        external_host,
    );
    let child_seam: subagent::ChildSeam = Arc::new(std::sync::OnceLock::new());
    let wake_slots = Arc::new(wake_custody::WakeSlots::default());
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
            status: session_status::SessionStatusEmitter::journaled(&ids, &clock, &hub, &gateway),
            permissions: Arc::clone(&permissions),
            tool_permissions: Arc::clone(&tool_permissions),
            mcp: Arc::clone(&mcp),
            plugins: Arc::clone(&plugins),
            session_capabilities: Arc::clone(&session_capabilities),
            native_mail: Arc::clone(&native_mail),
            child_seam: Arc::clone(&child_seam),
        },
        targets,
        credential,
        secondary_credentials,
        endpoint,
        limits,
    )?;
    let (prompt_mailbox, mut driver) = prompt_driver::PromptMailbox::new();
    let (runtime_generation, permission_view) = claim_store(&gateway, &clock)?;
    let session_ends = executor.session_ends();
    let application = Arc::new(ServerApplication {
        readers,
        #[cfg(test)]
        _test_provider: Arc::new(std::sync::OnceLock::new()),
        external_host,
        service_root: service_root.to_path_buf(),
        verified_carries: Arc::new(carry::VerifiedSessions::default()),
        wake_slots,
        prompt_mailbox,
        agent_activity: tokio::sync::watch::channel(()).0,
        writer_observations: super::writer_observation::WriterObservations::new(),
        hub,
        _gateway_owner: owner,
        gateway,
        sandbox_worktree_notices,
        ids,
        clock,
        providers: executor.provider_publication(),
        skills_watch: skills_watch::Watch::new(),
        executor: Arc::new(executor),
        permissions,
        permission_view,
        tool_permissions,
        session_capabilities,
        native_mail: (!ephemeral).then_some(native_mail),
        mcp,
        plugins,
        runtime_generation,
        metrics_bound: MetricsBound::PRODUCTION,
        launches: std::sync::Arc::new(launch_mode::Launches::default()),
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
    let generation = subagent::adopt_runtime(gateway, clock.now().as_millis())
        .map_err(ServerRefusal::Compose)?;
    let view = permission_view::PermissionView::attach(gateway).map_err(ServerRefusal::Compose)?;
    Ok((generation, view))
}

#[allow(clippy::too_many_arguments)]
fn open_live_executor(
    service_root: &Path,
    ephemeral: bool,
    deps: LiveDependencies,
    targets: ProviderTargetAuthority,
    credential: CredentialAuthority,
    secondary_credentials: Vec<(grapt_types::ProviderId, CredentialAuthority)>,
    endpoint: LiveEndpoint,
    limits: ProductionProviderLimits,
) -> Result<LiveExecutor, ServerRefusal> {
    let open = if ephemeral {
        LiveExecutor::open_ephemeral
    } else {
        LiveExecutor::open
    };
    open(
        service_root,
        deps,
        targets,
        credential,
        secondary_credentials,
        endpoint,
        limits,
    )
    .map_err(|error| ServerRefusal::Compose(error.to_string()))
}

fn attach_live_hooks(
    driver: &mut prompt_driver::PromptDriver,
    application: &Arc<ServerApplication>,
    child_seam: &subagent::ChildSeam,
    session_ends: Arc<hooks::session_end::SessionEnds>,
    ephemeral: bool,
) {
    driver.attach_mcp(application.mcp.clone());
    driver.attach_scan_indexes(application.inbox_gateway());
    // A `Weak`, so the application is not kept alive by the executor it
    // owns. `set` cannot fail here — this is the only writer — and a seam
    // that were somehow left empty refuses the child loudly rather than
    // skipping it.
    let _bound = child_seam.set(Arc::downgrade(application));
    if let Some(native) = &application.native_mail {
        driver.attach_native_mail(native.clone());
        native.attach_wake_application(Arc::downgrade(application));
        native.restore_selected();
    }
    lifecycle::attach_notice(driver, application);
    skills_watch::attach(driver, application);
    lifecycle::attach_close_grace(driver, application);
    if !ephemeral {
        driver.attach_session_ends(session_ends);
        driver.attach_auto_resume_app(Arc::clone(application));
    }
}
