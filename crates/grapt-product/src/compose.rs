use std::path::Path;
use std::sync::Arc;

use grapt_api::{DogfoodEventHub, PreparedApiHost, RunningApiHost, TokioDeadlineDriver};
use grapt_service::{
    AuthenticatedHealthProbe, ElectedControllerAuthority, HealthExpectation, ProbeOutcome,
    ServiceController,
};
use grapt_store::SystemClock;
use grapt_types::service::{
    Endpoint, EnvironmentReceipt, OwnerReceipt, ProcessId, ServiceRegistrationVersion,
    ServiceSlotId,
};

use crate::compose_host::{
    bind_loopback, drain_host, id, product_service, registration_was_released, stop_and_refuse,
};
use crate::fixture_seam::{self, HoldPoint};
use crate::handover::Admission;
use crate::input::{read_config, read_credential, Credential, ServiceConfig};
pub(crate) use crate::product_refusal::ProductRefusal;
use crate::ready;
use crate::receipt::LaunchReceipt;
pub(crate) use crate::server_composition::ServerComposition;
use crate::server_composition::ServiceDriver;
use crate::startup::StartupSnapshot;

pub(crate) mod embedded;
mod endpoint {
    //! Production-arm endpoint selection for service composition.

    use std::path::Path;

    use super::ProductRefusal;

    /// Resource limits share the same startup snapshot as endpoint selection.
    pub(super) fn provider_limits(
        root: &Path,
        config: &crate::input::ServiceConfig,
    ) -> Result<crate::production::ProductionProviderLimits, ProductRefusal> {
        let _ = crate::https_proxy::read(root)
            .map_err(|error| ProductRefusal::TerminalSetup(error.to_string()))?;
        let capacity = crate::providers::capacity::global(root)
            .map_err(|error| ProductRefusal::Input(error.to_string()))?;
        Ok(crate::production::ProductionProviderLimits {
            connect: std::time::Duration::from_millis(config.provider_connect_ms),
            // Older generated profiles used 60s. That exact value would
            // preempt the Step's longer retry windows. Leave other caps alone.
            response_head: match config.provider_response_head_ms {
                60_000 => grapt_runtime::step::RULED_STREAM_SILENCE,
                ms => std::time::Duration::from_millis(ms),
            },
            active_attempts: capacity.roots,
            child_attempts: capacity.children,
        })
    }
}
pub(crate) mod ephemeral;
pub(crate) mod external_host;
pub(crate) mod renewal;
mod setup;
mod terminal;
pub use terminal::run_service;
use terminal::Lifetime;

pub(crate) use crate::application_composition::HostMode;

pub fn run(service_root: &Path) -> Result<LaunchReceipt, ProductRefusal> {
    run_lifetime(service_root, Lifetime::Window, HostMode::Standalone)
}

pub fn run_terminal(
    service_root: &Path,
    notify_ready: bool,
) -> Result<LaunchReceipt, ProductRefusal> {
    run_lifetime(
        service_root,
        Lifetime::terminal(notify_ready)?,
        HostMode::Standalone,
    )
    .map_err(terminal::redact)
}

/// Serve `composition` on its own host thread for an in-process owner.
pub(crate) fn spawn_embedded(
    composition: embedded::Composition,
) -> std::io::Result<embedded::Owner> {
    embedded::launch(move |control| {
        match composition {
            embedded::Composition::Profile(root) => {
                run_lifetime(&root, Lifetime::Embedded(control), HostMode::Standalone).map(drop)
            }
            embedded::Composition::Ephemeral(root) => {
                ephemeral::run_with(&root, || Ok(Lifetime::Embedded(control)))
            }
        }
        .map_err(embedded_refusal)
    })
}

/// The full reason goes to the host's log; the owner shows the repair.
fn embedded_refusal(error: ProductRefusal) -> embedded::Refusal {
    grapt_extensions::server_log::error(format_args!("embedded host refused: {error}"));
    embedded::Refusal {
        contended: matches!(error, ProductRefusal::Contended(_)),
        reason: terminal::redact(error).to_string(),
    }
}

pub(crate) fn run_connections(service_root: &Path) -> Result<LaunchReceipt, ProductRefusal> {
    setup::administration(service_root).map_err(terminal::redact)
}

/// Serve after an explicitly invoked, validated service handover.
///
/// The whole operation, in the order that makes it a gate: validate FIRST, with
/// the store still closed, then let the ordinary composition open it and serve.
/// `PlatformOwner::prepare` migrates the service database in place under
/// `Migrate` authority, so a check placed after it would run after the very
/// change it exists to gate.
///
/// The explicit CLI operation enters this sequence; ordinary startup shares
/// election exclusion but does not produce handover evidence.
pub(crate) fn serve_after_handover(
    service_root: &Path,
    request: crate::handover::HandoverRequest,
) -> Result<LaunchReceipt, ProductRefusal> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| ProductRefusal::Compose(error.to_string()))?;
    let validated = runtime.block_on(crate::handover::validate(&request))?;
    drop(runtime);
    run_inner(service_root, Admission::Handover(Box::new(validated)))
}

fn run_lifetime(
    service_root: &Path,
    lifetime: Lifetime,
    host_mode: HostMode,
) -> Result<LaunchReceipt, ProductRefusal> {
    setup::run_lifetime(service_root, lifetime, host_mode)
}

pub(crate) fn run_inner(
    service_root: &Path,
    admission: Admission,
) -> Result<LaunchReceipt, ProductRefusal> {
    setup::run_inner(service_root, admission)
}

fn run_with_platform(
    service_root: &Path,
    platform: grapt_platform::PlatformOwner,
    renewed: renewal::StartupRenewal,
    handover: Admission,
    lifetime: Lifetime,
    protection: grapt_login::profile_security::ProtectionBatch,
    host_mode: HostMode,
) -> Result<LaunchReceipt, ProductRefusal> {
    let config = read_config(
        &service_root.join("service.conf"),
        platform.build().as_str(),
    )?;
    let _ = crate::https_proxy::read(service_root)
        .map_err(|error| ProductRefusal::TerminalSetup(error.to_string()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| ProductRefusal::Compose(error.to_string()))?;
    let mut parts = platform
        .into_provider_parts()
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    let secondary_credentials = renewed.apply(&mut parts)?;
    let (mut store, targets, _build, credential, _first_contact) = parts.into_components();
    crate::commit_executor::install(&mut store);
    let application = crate::application_composition::production_composition(
        service_root,
        store,
        crate::assembly::ProviderWiring {
            targets,
            credential,
            secondary_credentials,
            histories: renewed.into_histories(),
            endpoint: crate::providers::endpoint::provider_endpoint()
                .map_err(|error| ProductRefusal::Compose(error.to_string()))?,
            limits: endpoint::provider_limits(service_root, &config)?,
        },
        config.close_grace_ms.map_or(
            grapt_api::wire::DEFAULT_CLOSE_GRACE,
            std::time::Duration::from_millis,
        ),
        host_mode,
        runtime.handle(),
    )?;
    let credential = read_credential(&service_root.join("basic.credential"))?;
    let probe_secret = credential.secret.clone();
    // Startup is complete. Later credential transactions open their own
    // protection scopes.
    protection
        .finish()
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    runtime.block_on(run_ready_with_application(
        service_root,
        config,
        credential,
        probe_secret,
        application,
        handover,
        lifetime,
    ))
}

#[cfg(test)]
async fn run_ready(
    service_root: &Path,
    config: ServiceConfig,
    credential: Credential,
    probe_secret: String,
) -> Result<LaunchReceipt, ProductRefusal> {
    let listener = bind_loopback().await?;
    run_ready_on_listener(service_root, config, credential, probe_secret, listener).await
}

async fn run_ready_with_application(
    service_root: &Path,
    config: ServiceConfig,
    credential: Credential,
    probe_secret: String,
    application: ServerComposition,
    handover: Admission,
    lifetime: Lifetime,
) -> Result<LaunchReceipt, ProductRefusal> {
    let listener = bind_loopback().await?;
    run_ready_on_listener_inner(
        service_root,
        config,
        credential,
        probe_secret,
        listener,
        Some(application),
        (handover, lifetime),
    )
    .await
}

#[cfg(test)]
async fn run_ready_on_listener(
    service_root: &Path,
    config: ServiceConfig,
    credential: Credential,
    probe_secret: String,
    listener: grapt_api::location::BoundListener,
) -> Result<LaunchReceipt, ProductRefusal> {
    run_ready_on_listener_inner(
        service_root,
        config,
        credential,
        probe_secret,
        listener,
        None,
        (Admission::Ordinary(None), Lifetime::Window),
    )
    .await
}

async fn run_ready_on_listener_inner(
    service_root: &Path,
    mut config: ServiceConfig,
    credential: Credential,
    probe_secret: String,
    listener: grapt_api::location::BoundListener,
    mut application: Option<ServerComposition>,
    (handover, mut lifetime): (Admission, Lifetime),
) -> Result<LaunchReceipt, ProductRefusal> {
    let pid = ProcessId::new(std::process::id())
        .ok_or_else(|| ProductRefusal::Compose("process id was zero".to_owned()))?;
    let slot = id(ServiceSlotId::new(config.slot.clone()), "service slot")?;
    let environment = id(
        EnvironmentReceipt::new(config.environment.clone()),
        "environment receipt",
    )?;
    let startup = StartupSnapshot::read(service_root, &slot, &environment)?;
    let instance = match &handover {
        Admission::Handover(proof) => proof.successor().clone(),
        Admission::Ordinary(_) => startup.instance(&config.instance)?,
    };
    config.instance = instance.as_str().to_owned();
    let version = id(
        ServiceRegistrationVersion::new(config.version.clone()),
        "service version",
    )?;
    let limits = crate::compose_host::configured_host_limits(&config)?;
    let mut prompt_driver = application
        .as_mut()
        .and_then(|composition| composition.driver.take());
    let shutdown_hub = application
        .as_ref()
        .map(|composition| Arc::clone(&composition.hub));
    let service = product_service(&limits, &credential, pid, &config, application)?;
    if let Some(driver) = prompt_driver.as_mut() {
        attach_auto_resume(driver, &service, &credential.username, &probe_secret);
    }
    let local = lifetime.is_embedded().then(|| service.clone());
    let host = PreparedApiHost::new(
        listener,
        service,
        limits,
        Arc::new(TokioDeadlineDriver::new()),
    )
    .map_err(|error| ProductRefusal::Compose(error.to_string()))?
    .start();
    let endpoint = match Endpoint::new(format!("http://{}", host.ready().observed_address())) {
        Some(endpoint) => endpoint,
        None => {
            return stop_and_refuse(
                host,
                ProductRefusal::Compose("observed endpoint was invalid".to_owned()),
            )
            .await;
        }
    };
    if let Some(service) = local {
        lifetime.stage(|| embedded::Ready {
            service,
            username: credential.username.clone(),
            secret: probe_secret.clone(),
            endpoint: endpoint.as_str().to_owned(),
        });
    }
    let declared = OwnerReceipt::new(
        slot,
        instance,
        environment,
        startup.generation(),
        pid,
        endpoint,
    );
    // Keep the startup election through listener shutdown if the probe refuses.
    let probe_outcome = match probe_ready_owner(
        &declared,
        &config.build,
        credential.username,
        probe_secret,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => return stop_and_refuse(host, error).await,
    };
    let registration = match register_ready_owner(
        service_root,
        declared,
        startup,
        handover,
        &version,
        probe_outcome,
    )
    .await
    {
        Ok(registration) => registration,
        Err(error) => return stop_and_refuse(host, error).await,
    };
    finish_ready_host(
        service_root,
        config,
        registration,
        host,
        lifetime,
        prompt_driver,
        shutdown_hub,
    )
    .await
}

/// Resumed work runs as the service's own principal, sealed at its ingress.
fn attach_auto_resume(
    driver: &mut ServiceDriver,
    service: &grapt_api::AuthenticatedApiService,
    username: &str,
    secret: &str,
) {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{secret}"));
    let presented = grapt_api::PresentedCredential::new(format!("Basic {encoded}"));
    match service.authenticate_credential(&presented) {
        Ok(principal) => driver.attach_auto_resume_principal(principal),
        Err(error) => grapt_extensions::server_log::warn(format_args!(
            "startup warning reason=auto-resume-principal-refused detail={error:?}"
        )),
    }
}

struct ReadyRegistration {
    declared: OwnerReceipt,
    authority: ElectedControllerAuthority,
    handover: Option<crate::handover::HandoverReceipt>,
}

async fn probe_ready_owner(
    declared: &OwnerReceipt,
    build: &str,
    username: String,
    probe_secret: String,
) -> Result<ProbeOutcome, ProductRefusal> {
    let expectation = HealthExpectation::new(declared.clone(), build.to_owned())
        .map_err(|error| ProductRefusal::Probe(error.to_string()))?;
    let probe = AuthenticatedHealthProbe::new(username, probe_secret, expectation)
        .map_err(|error| ProductRefusal::Probe(error.to_string()))?;
    probe
        .probe()
        .await
        .map_err(|error| ProductRefusal::Probe(error.to_string()))
}

async fn register_ready_owner(
    service_root: &Path,
    declared: OwnerReceipt,
    startup: StartupSnapshot,
    handover: Admission,
    version: &ServiceRegistrationVersion,
    probe_outcome: ProbeOutcome,
) -> Result<ReadyRegistration, ProductRefusal> {
    let (authority, handover) = match handover {
        Admission::Ordinary(Some(authority)) => (
            startup
                .commit_elected(service_root, &declared, probe_outcome, version, authority)
                .await?,
            None,
        ),
        Admission::Ordinary(None) => (
            startup
                .commit(service_root, &declared, probe_outcome, version)
                .await?,
            None,
        ),
        Admission::Handover(validated) => {
            let (authority, receipt) = crate::handover::acquire_and_elect(
                *validated,
                service_root,
                &declared,
                probe_outcome,
                version,
            )?;
            (authority, Some(receipt))
        }
    };
    Ok(ReadyRegistration {
        declared,
        authority,
        handover,
    })
}

async fn finish_ready_host(
    service_root: &Path,
    config: ServiceConfig,
    registration: ReadyRegistration,
    host: RunningApiHost,
    lifetime: Lifetime,
    mut prompt_driver: Option<ServiceDriver>,
    shutdown_hub: Option<Arc<DogfoodEventHub>>,
) -> Result<LaunchReceipt, ProductRefusal> {
    let ReadyRegistration {
        declared,
        authority,
        handover,
    } = registration;
    let clock = SystemClock;
    let controller = ServiceController::new(
        declared.slot().clone(),
        declared.environment().clone(),
        &authority,
        &clock,
    );
    fixture_seam::hold(HoldPoint::ServeBeforeReady).await;
    let ready_refusal = ready::publish(
        service_root,
        &declared,
        config.serve_window_ms,
        &config.build,
    )
    .err();
    // The seat reports for a service that has been admitted and is ready.
    let seat = match (&shutdown_hub, &ready_refusal) {
        (Some(hub), None) => crate::stateengine_seat::install(
            hub,
            service_root,
            prompt_driver.as_mut().map(ServiceDriver::seat_wake),
        ),
        _ => None,
    };
    let execution_refusal = if ready_refusal.is_none() {
        let refusal =
            terminal::until(lifetime, config.serve_window_ms, prompt_driver.as_mut()).await;
        fixture_seam::hold(HoldPoint::ServeWindowEnd).await;
        refusal
    } else {
        None
    };
    // The seat stops first, so it never subscribes to a hub that is ending;
    // its last idle report waits briefly, and never on this runtime.
    if let Some(seat) = seat {
        let _stopped = tokio::task::spawn_blocking(move || drop(seat)).await;
    }
    if let Some(hub) = &shutdown_hub {
        hub.shutdown();
    }
    let exit = drain_host(host).await;
    crate::diagnostics::report(format!("service listener stopped outcome={exit:?}"));
    // Ready custody retires before the registration it is attributed to: an
    // interruption between them leaves a registered owner a successor can
    // observe dead, never an empty slot holding an unattributable receipt.
    let ready_retired = if ready_refusal.is_none() {
        ready::retire(
            service_root,
            &declared,
            config.serve_window_ms,
            &config.build,
        )
        .map_err(|error| ProductRefusal::Shutdown(error.to_string()))?
    } else {
        false
    };
    let released = controller
        .discover()
        .map_err(|error| error.to_string())
        .and_then(|registered| {
            controller
                .stop(&registered, &declared)
                .map_err(|error| error.to_string())
        })
        .map_err(ProductRefusal::Shutdown)?;
    let registration_released = registration_was_released(&released);
    if !registration_released {
        return Err(ProductRefusal::Shutdown(format!("{released:?}")));
    }
    if let Some(refusal) = ready_refusal {
        return Err(ProductRefusal::Custody(refusal.to_string()));
    }
    if let Some(refusal) = execution_refusal {
        return Err(ProductRefusal::Shutdown(refusal));
    }
    if ready_refusal.is_none() && !ready_retired {
        return Err(ProductRefusal::Shutdown(
            "matching ready receipt was absent during retirement".to_owned(),
        ));
    }
    Ok(LaunchReceipt {
        schema: "grapt.product.launch.v1",
        outcome: "served",
        pid: declared.pid().value(),
        endpoint: declared.endpoint().as_str().to_owned(),
        build: config.build,
        environment: config.environment,
        service_instance: config.instance,
        registration_released,
        handover: handover.map(crate::handover::HandoverReceipt::into_evidence),
    })
}

#[cfg(test)]
mod tests;
