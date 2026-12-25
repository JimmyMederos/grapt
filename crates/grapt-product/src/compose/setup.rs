//! A real authenticated service can bind before it has provider authority.
use std::path::Path;
use std::sync::Arc;

use crate::handover::Admission;
use crate::input::{read_config, read_credential};
use crate::product_refusal::ProductRefusal;
use crate::receipt::LaunchReceipt;
use crate::server_composition::{ServerComposition, ServiceDriver};

use super::{endpoint, renewal, run_ready_with_application, run_with_platform, HostMode, Lifetime};

pub(super) fn initialize_if_absent(root: &Path) -> Result<(), ProductRefusal> {
    match std::fs::symlink_metadata(root) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::connection_setup::first_use::initialize_empty_profile(root)
                .map(|_| ())
                .map_err(|error| ProductRefusal::Input(error.into()))
        }
        Err(error) => Err(ProductRefusal::Input(format!(
            "profile is unreadable: {:?}",
            error.kind()
        ))),
    }
}

pub(super) fn run(
    root: &Path,
    build: grapt_platform::BuildAttribution,
    admission: Admission,
    lifetime: Lifetime,
    protection: grapt_login::profile_security::ProtectionBatch,
    host_mode: HostMode,
) -> Result<LaunchReceipt, ProductRefusal> {
    run_owned(
        root, build, admission, lifetime, false, protection, host_mode,
    )
}

fn run_owned(
    root: &Path,
    build: grapt_platform::BuildAttribution,
    admission: Admission,
    lifetime: Lifetime,
    administration: bool,
    protection: grapt_login::profile_security::ProtectionBatch,
    host_mode: HostMode,
) -> Result<LaunchReceipt, ProductRefusal> {
    let config = read_config(&root.join("service.conf"), build.as_str())?;
    let credential = read_credential(&root.join("basic.credential"))?;
    let secret = credential.secret.clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| ProductRefusal::Compose(error.to_string()))?;
    let hub = crate::application::event_hub()
        .map_err(|error| ProductRefusal::Compose(error.to_string()))?;
    crate::stream_diagnostics::install(&hub, root);
    let limits = endpoint::provider_limits(root, &config)?;
    let (owner, receiver) = if administration {
        crate::connection_setup::ConnectionSetup::administration(
            root,
            Arc::clone(&hub),
            limits,
            matches!(host_mode, HostMode::External),
        )
    } else {
        crate::connection_setup::ConnectionSetup::pending(
            root,
            Arc::clone(&hub),
            limits,
            matches!(host_mode, HostMode::External),
        )
    };
    owner.start_catalog_refresh(runtime.handle());
    owner.start_chatgpt_discovery_refresh(runtime.handle());
    let composition = ServerComposition {
        ports: owner.ports(),
        integrations: Some(owner),
        installer: Some(Arc::new(crate::plugin_install::Installer::new(root))),
        hub,
        driver: Some(ServiceDriver::pending(receiver)),
    };
    protection
        .finish()
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    runtime.block_on(run_ready_with_application(
        root,
        config,
        credential,
        secret,
        composition,
        admission,
        lifetime,
    ))
}

pub(super) fn run_lifetime(
    service_root: &Path,
    lifetime: Lifetime,
    host_mode: HostMode,
) -> Result<LaunchReceipt, ProductRefusal> {
    let protection = grapt_login::profile_security::ProtectionBatch::begin()
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    if !matches!(&lifetime, Lifetime::Window) {
        initialize_if_absent(service_root)?;
    }
    if let Some(build) = grapt_platform::PublishedConfig::empty_profile_build(service_root, None)
        .map_err(|error| lifetime.platform(error))?
    {
        let admission = Admission::Ordinary(Some(crate::startup::acquire(service_root)?));
        return run(
            service_root,
            build,
            admission,
            lifetime,
            protection,
            host_mode,
        );
    }
    let _ = crate::https_proxy::read(service_root)
        .map_err(|error| ProductRefusal::TerminalSetup(error.to_string()))?;
    let renewed = renewal::before_start(service_root, None)?;
    let inputs = grapt_platform::PlatformOwner::inspect_for_build(service_root, None)
        .map_err(|error| lifetime.platform(error))?;
    let admission = Admission::Ordinary(Some(crate::startup::acquire(service_root)?));
    let platform = observe_migration(service_root, || inputs.open())
        .map_err(|error| lifetime.platform(error))?;
    run_with_platform(
        service_root,
        platform,
        renewed,
        admission,
        lifetime,
        protection,
        host_mode,
    )
}

pub(super) fn run_inner(
    service_root: &Path,
    admission: Admission,
) -> Result<LaunchReceipt, ProductRefusal> {
    let protection = grapt_login::profile_security::ProtectionBatch::begin()
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    if let Some(build) = grapt_platform::PublishedConfig::empty_profile_build(
        service_root,
        admission.expected_build(),
    )
    .map_err(crate::installation::platform_refusal)?
    {
        return run(
            service_root,
            build,
            admission,
            Lifetime::Window,
            protection,
            HostMode::Standalone,
        );
    }
    let _ = crate::https_proxy::read(service_root)
        .map_err(|error| ProductRefusal::TerminalSetup(error.to_string()))?;
    let renewed = renewal::before_start(service_root, admission.expected_build())?;
    let (platform, admission) = admission.prepare_platform(service_root)?;
    run_with_platform(
        service_root,
        platform,
        renewed,
        admission,
        Lifetime::Window,
        protection,
        HostMode::Standalone,
    )
}

/// Explicit operator startup shares service election and profile publication,
/// but does not renew or open the sign-in the user is trying to repair.
pub(super) fn administration(root: &Path) -> Result<LaunchReceipt, ProductRefusal> {
    let protection = grapt_login::profile_security::ProtectionBatch::begin()
        .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
    initialize_if_absent(root)?;
    let empty = grapt_platform::PublishedConfig::empty_profile_build(root, None)
        .map_err(crate::installation::platform_refusal)?;
    let config = if empty.is_none() {
        Some(
            grapt_platform::PublishedConfig::load_for_build(root, None)
                .map_err(crate::installation::platform_refusal)?,
        )
    } else {
        None
    };
    let admission = Admission::Ordinary(Some(crate::startup::acquire(root)?));
    let build = match config {
        Some(config) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| ProductRefusal::Compose(error.to_string()))?;
            runtime
                .block_on(grapt_login::chatgpt::recover_pending_switch(root))
                .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
            let config = grapt_platform::PublishedConfig::load_for_build(
                root,
                Some(config.build().as_str()),
            )
            .map_err(crate::installation::platform_refusal)?;
            config
                .ensure_connection_store()
                .map_err(|error| ProductRefusal::Platform(error.to_string()))?;
            config.build().clone()
        }
        None => {
            empty.ok_or_else(|| ProductRefusal::Input("profile setup header changed".into()))?
        }
    };
    run_owned(
        root,
        build,
        admission,
        Lifetime::terminal(false)?,
        true,
        protection,
        HostMode::Standalone,
    )
}

// Only the elected owner reaches this synchronous open. A fresh launch ID
// prevents a previous process with the same PID from extending this launch.
fn observe_migration<T>(root: &Path, open: impl FnOnce() -> T) -> T {
    let Ok(id) = std::env::var(grapt_service::launcher_environment::MIGRATION_LAUNCH) else {
        return open();
    };
    if id.len() > 64 || id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return open();
    }
    let path = root.join(format!(".migration-{}-{id}", std::process::id()));
    // Created on the first report, so an open without migration work
    // leaves no record. A heartbeat thread can report concurrently.
    let progress = std::sync::OnceLock::new();
    grapt_store::migration::preflight::with_migration_progress(
        move || {
            if let Some(record) = progress.get_or_init(|| Progress::create(path.clone()).ok()) {
                record.advance();
            }
        },
        open,
    )
}

struct Progress {
    path: std::path::PathBuf,
    handle: same_file::Handle,
    started: tokio::time::Instant,
    count: std::sync::atomic::AtomicU64,
    // Milliseconds since `started` before which another report is ignored.
    next: std::sync::atomic::AtomicU64,
    busy: std::sync::atomic::AtomicBool,
}

impl Progress {
    fn create(path: std::path::PathBuf) -> std::io::Result<Self> {
        let file = std::fs::File::create_new(&path)?;
        file.try_lock().map_err(std::io::Error::other)?;
        Ok(Self {
            path,
            handle: same_file::Handle::from_file(file)?,
            started: tokio::time::Instant::now(),
            count: std::sync::atomic::AtomicU64::new(0),
            next: std::sync::atomic::AtomicU64::new(0),
            busy: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn advance(&self) {
        use std::sync::atomic::Ordering;
        let now = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if now < self.next.load(Ordering::Relaxed) || self.busy.swap(true, Ordering::Acquire) {
            return;
        }
        self.next
            .store(now.saturating_add(1_000), Ordering::Relaxed);
        // The length itself is the counter. No torn record or growing log.
        let count = self.count.load(Ordering::Relaxed);
        if count < 3600 && self.handle.as_file().set_len(count + 1).is_ok() {
            self.count.store(count + 1, Ordering::Relaxed);
        }
        self.busy.store(false, Ordering::Release);
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.path.symlink_metadata().is_ok_and(|m| m.is_file())
            && same_file::Handle::from_path(&self.path).is_ok_and(|held| held == self.handle)
        {
            let _removed = std::fs::remove_file(&self.path);
        }
    }
}
