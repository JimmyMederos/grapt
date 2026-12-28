//! Detached service owner spawning, readiness waiting, and `service` subcommand.

use std::io;

use super::{
    diagnostic_exit, emit_service, output_failure, output_sink, reap_embedded_failure,
    reap_failed_launch, ServiceOwner,
};
use crate::command::ServiceAction;
use crate::{
    ApiClient, ChildLiveness, CliLimits, CommandFailure, DiscoveryError, ExitClass, OutputMode,
    ReadinessWait, ServiceDiscovery,
};

/// The client for a child that became ready, or the refusal for one that did
/// not, with the child killed and reaped unless its exit already reaped it.
pub(super) async fn launched(
    ready: Result<crate::DiscoveredService, ReadinessWait>,
    child: tokio::process::Child,
    child_pid: u32,
    limits: CliLimits,
) -> Result<ApiClient, CommandFailure> {
    let failure = match ready {
        Ok(service) => match ApiClient::from_embedded(&service, child, limits) {
            Ok(client) => return Ok(client),
            // A refused client hands the child back for the same cleanup.
            Err((error, child)) => {
                let failure = CommandFailure::caused_by(ExitClass::Protocol, error);
                return Err(reap_embedded_failure(failure, child).await);
            }
        },
        // The status read that saw the exit already reaped the child.
        Err(ReadinessWait::Child(message)) => {
            return Err(CommandFailure::new(ExitClass::Child, message));
        }
        // Unknown child state: kill and reap before refusing.
        Err(ReadinessWait::StatusFailed(message)) => CommandFailure::new(ExitClass::Child, message),
        Err(ReadinessWait::Discovery(error)) => {
            CommandFailure::caused_by(ExitClass::Discovery, error)
        }
        Err(ReadinessWait::Window(observation)) => CommandFailure::new(
            ExitClass::Child,
            crate::discovery::window_refusal(EMBEDDED_WINDOW, child_pid, &observation),
        ),
    };
    Err(reap_embedded_failure(failure, child).await)
}

/// The refusal when an embedded child exhausts the launch window.
const EMBEDDED_WINDOW: &str =
    "embedded child did not publish its own attributed readiness within the finite launch window";

/// The refusal when a started service owner exhausts the launch window.
const SERVICE_WINDOW: &str =
    "child did not publish its own attributed readiness within the finite launch window";

pub async fn launch(
    service_root: std::path::PathBuf,
    product_binary: std::path::PathBuf,
    output: OutputMode,
    limits: CliLimits,
) -> u8 {
    let mut sink = output_sink(output, limits);
    match start_service(service_root, product_binary).await {
        Ok(service) => match emit_service(&mut sink, &service, "launched") {
            Ok(()) => ExitClass::Success.code(),
            Err(error) => output_failure(&mut sink, error),
        },
        Err((class, message)) => diagnostic_exit(&mut sink, class, &message),
    }
}

/// Starts the product as the service owner of `service_root` and waits for its
/// own attributed readiness.
pub(super) async fn start_service(
    service_root: std::path::PathBuf,
    product_binary: std::path::PathBuf,
) -> Result<crate::DiscoveredService, (ExitClass, String)> {
    start_service_inner(service_root.clone(), product_binary)
        .await
        .map_err(|(class, message)| (class, crate::server_log::failure(&service_root, message)))
}

async fn start_service_inner(
    service_root: std::path::PathBuf,
    product_binary: std::path::PathBuf,
) -> Result<crate::DiscoveredService, (ExitClass, String)> {
    crate::client::chatgpt::renew_before_start(&service_root)
        .await
        .map_err(|error| (ExitClass::Discovery, error.to_string()))?;
    // Held until the child is ready, and so holds its own shared guard.
    let server = crate::installation::server_launch(&product_binary)
        .map_err(|error| (ExitClass::Child, error.to_string()))?;
    let launch = crate::discovery::MigrationLaunch::mint()
        .map_err(|error| (ExitClass::Child, error.to_string()))?;
    let mut child = spawn_service_owner(server.binary(), &service_root, &launch)
        .map_err(|error| (ExitClass::Child, error.to_string()))?;
    let child_pid = child
        .id()
        .ok_or_else(|| (ExitClass::Child, "child has no process identity".to_owned()))?;
    let discovery = ServiceDiscovery::try_new(service_root, env!("CARGO_PKG_VERSION"))
        .map_err(|error| (ExitClass::Discovery, error.to_string()))?;
    let child_alive = || match child.try_wait() {
        Ok(Some(status)) => ChildLiveness::Exited(status.to_string()),
        Ok(None) => ChildLiveness::Alive,
        Err(error) => ChildLiveness::StatusFailed(error.to_string()),
    };
    let ready = discovery
        .await_child_readiness(child_pid, child_alive, Some(&launch))
        .await;
    let started = match ready {
        Ok(service) => Ok(service),
        // The status read that saw the exit already reaped the child.
        Err(ReadinessWait::Child(message)) => Err((ExitClass::Child, message)),
        // Unknown child state: kill and reap before refusing.
        Err(ReadinessWait::StatusFailed(message)) => {
            Err((ExitClass::Child, reap_failed_launch(message, child).await))
        }
        Err(ReadinessWait::Discovery(error)) => Err((
            ExitClass::Discovery,
            reap_failed_launch(error.to_string(), child).await,
        )),
        Err(ReadinessWait::Window(observation)) => Err((
            ExitClass::Child,
            reap_failed_launch(
                crate::discovery::window_refusal(SERVICE_WINDOW, child_pid, &observation),
                child,
            )
            .await,
        )),
    };
    // Released once the child is ready, or killed and reaped.
    drop(server);
    started
}

fn spawn_service_owner(
    product_binary: &std::path::Path,
    service_root: &std::path::Path,
    migration: &crate::discovery::MigrationLaunch,
) -> io::Result<ServiceOwner> {
    // The product serves only `--port 0`: it binds and publishes its own port.
    let stderr = crate::server_log::open(service_root)?;
    let arguments = [
        std::ffi::OsStr::new("serve-service"),
        std::ffi::OsStr::new("--service"),
        service_root.as_os_str(),
        std::ffi::OsStr::new("--port"),
        std::ffi::OsStr::new("0"),
    ];
    #[cfg(windows)]
    {
        let mut launch = windows_spawn::Command::new(product_binary);
        if grapt_service::launcher_environment::require_unbound().is_err() {
            launch.env(crate::stateengine_runtime::DISABLE_VARIABLE, "1");
        }
        for (name, _) in std::env::vars_os() {
            if grapt_service::launcher_environment::is_inherited_only_by_its_target(&name) {
                launch.env_remove(name);
            }
        }
        launch
            .env(migration.name(), migration.as_str())
            .args(arguments)
            .stdin(windows_spawn::Stdio::null())
            .stdout(windows_spawn::Stdio::null())
            .stderr(stderr)
            .spawn()
            .map(ServiceOwner::Listed)
    }
    #[cfg(not(windows))]
    {
        let mut launch = tokio::process::Command::new(product_binary);
        crate::stateengine_runtime::prepare_service(launch.as_std_mut());
        launch
            .env(migration.name(), migration.as_str())
            .args(arguments)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(stderr))
            .process_group(0)
            .kill_on_drop(false)
            .spawn()
            .map(ServiceOwner::Std)
    }
}

/// `service status` and `service start` render as the TypeScript CLI did: the
/// service URL on one line, or `stopped` when no live service is registered.
pub(super) async fn service(
    action: ServiceAction,
    service_root: std::path::PathBuf,
    product_binary: Option<std::path::PathBuf>,
    limits: CliLimits,
) -> u8 {
    let mut sink = output_sink(OutputMode::Text, limits);
    let rendered = match (action, product_binary) {
        (ServiceAction::Start, Some(product_binary)) => {
            match start_service(service_root, product_binary).await {
                Ok(service) => service.endpoint().to_owned(),
                Err((class, message)) => return diagnostic_exit(&mut sink, class, &message),
            }
        }
        (ServiceAction::Start, None) => {
            return diagnostic_exit(
                &mut sink,
                ExitClass::Usage,
                &"service start requires --product",
            );
        }
        (ServiceAction::Status, _) => {
            let discovered =
                match ServiceDiscovery::try_new(service_root, env!("CARGO_PKG_VERSION")) {
                    Ok(discovery) => discovery.discover().await,
                    Err(error) => return diagnostic_exit(&mut sink, ExitClass::Discovery, &error),
                };
            match discovered {
                Ok(service) => service.endpoint().to_owned(),
                Err(DiscoveryError::Absent | DiscoveryError::Stale(_)) => "stopped".to_owned(),
                Err(error) => return diagnostic_exit(&mut sink, ExitClass::Discovery, &error),
            }
        }
    };
    match sink.text(&rendered) {
        Ok(()) => ExitClass::Success.code(),
        Err(error) => output_failure(&mut sink, error),
    }
}

#[cfg(all(test, unix))]
mod server_log_tests {
    #[tokio::test]
    async fn service_owner_stderr_and_failure_use_the_profile_log(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = crate::testfs::ScratchDir::new("owner-log")?;
        let product = root.join("product");
        crate::testfs::write_executable(
            &product,
            b"#!/bin/sh\necho owner-server-diagnostic >&2\nexit 3\n",
        )?;
        let outcome = super::start_service(root.to_path_buf(), product).await;
        let bytes = std::fs::read(root.join("logs/server.log"))?;
        let (_, message) = outcome.err().ok_or("stub server must refuse")?;
        assert!(message.contains("exit status: 3"));
        assert!(message.contains(&format!(
            "server log: {}",
            root.join("logs/server.log").display()
        )));
        assert_eq!(bytes, b"owner-server-diagnostic\n");
        Ok(())
    }
}
