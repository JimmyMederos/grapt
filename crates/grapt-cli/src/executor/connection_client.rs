//! One-shot operators borrow a running service or own its ordinary terminal lifetime,
//! on a named profile or the user's default one.
use std::time::Duration;

use super::*;
use crate::host::{Host, StartPurpose};
use std::path::{Path, PathBuf};

type Failure = (ExitClass, String);

pub(super) async fn open(
    root: &Path,
    create: bool,
    limits: CliLimits,
    host: &Host,
) -> Result<Option<ApiClient>, CommandFailure> {
    let present = match tokio::fs::symlink_metadata(root).await {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            let message = format!("profile is unreadable: {:?}", error.kind());
            return Err(
                CommandFailure::caused_by(ExitClass::Discovery, error).with_message(message)
            );
        }
    };
    if !present && !create {
        return Ok(None);
    }
    let discovery = discovery_of(root)?;
    if present {
        if let Some(client) = running(&discovery, limits).await? {
            return Ok(Some(client));
        }
    }
    let purpose = StartPurpose::Connections { exists: present };
    let result = match host.start_service(root.to_path_buf(), None, purpose).await {
        Some(hosted) => hosted.map_err(CommandFailure::from),
        None => {
            let binary = product_binary(host)?;
            if !present {
                crate::client::terminal::create_profile_parent(root)
                    .map_err(|error| CommandFailure::caused_by(ExitClass::Usage, error))?;
            }
            // A missing profile must be created by the product before log preparation.
            super::embedded_client_mode(
                binary,
                root.to_path_buf(),
                limits,
                "serve-connections",
                present,
            )
            .await
        }
    };
    match result {
        Ok(client) => Ok(Some(client)),
        // An incumbent may have won election between discovery and launch:
        // borrow it once it is ready. There is no write or launch retry.
        Err(original) => borrow_winner(&discovery, limits)
            .await
            .map_or(Err(original), |client| client.map(Some)),
    }
}

/// A command that names no connection: the user's default profile, through
/// its running service or one this command owns until it exits.
pub(super) async fn default_profile(
    limits: CliLimits,
    host: &Host,
) -> Result<ApiClient, CommandFailure> {
    profile_service(default_root().await?, limits, host).await
}

/// The user's default profile for a long-lived ACP client: borrow its running
/// service or start a detached `serve-service` owner that outlives this
/// process. Hosts without a product binary fall back to [`profile_service`].
pub(super) async fn default_profile_detached(
    limits: CliLimits,
    host: &Host,
) -> Result<ApiClient, CommandFailure> {
    profile_service_detached(default_root().await?, limits, host).await
}

async fn profile_service_detached(
    root: PathBuf,
    limits: CliLimits,
    host: &Host,
) -> Result<ApiClient, CommandFailure> {
    let discovery = discovery_of(&root)?;
    if let Some(client) = running(&discovery, limits).await? {
        return Ok(client);
    }
    let Some(product) = host.product_binary() else {
        return profile_service(root, limits, host).await;
    };
    match super::launch::start_service(root, product).await {
        Ok(service) => ApiClient::from_discovered(&service, limits)
            .map_err(|error| CommandFailure::caused_by(ExitClass::Protocol, error)),
        Err((class, message)) => borrow_winner(&discovery, limits)
            .await
            .unwrap_or_else(|| Err(CommandFailure::new(class, message))),
    }
}

/// The default profile's running service, if one is running; nothing is
/// started.
pub(super) async fn running_default_profile(
    limits: CliLimits,
) -> Result<Option<ApiClient>, CommandFailure> {
    running(&discovery_of(&default_root().await?)?, limits).await
}

/// `root`'s running service, or one this command owns until it exits.
async fn profile_service(
    root: PathBuf,
    limits: CliLimits,
    host: &Host,
) -> Result<ApiClient, CommandFailure> {
    let discovery = discovery_of(&root)?;
    if let Some(client) = running(&discovery, limits).await? {
        return Ok(client);
    }
    match super::command_service(None, root, limits, host).await {
        Ok(client) => Ok(client),
        // Another command may have won the profile's election between the
        // discovery above and this start: borrow its service. There is no
        // start retry.
        Err(original) => borrow_winner(&discovery, limits)
            .await
            .unwrap_or(Err(original)),
    }
}

fn discovery_of(root: &Path) -> Result<ServiceDiscovery, CommandFailure> {
    ServiceDiscovery::try_new(root.to_path_buf(), env!("CARGO_PKG_VERSION"))
        .map_err(|error| CommandFailure::caused_by(ExitClass::Discovery, error))
}

/// The service `discovery` finds running, or none when none is.
async fn running(
    discovery: &ServiceDiscovery,
    limits: CliLimits,
) -> Result<Option<ApiClient>, CommandFailure> {
    match discovery.discover().await {
        Ok(service) => ApiClient::from_discovered(&service, limits)
            .map(Some)
            .map_err(|error| CommandFailure::caused_by(ExitClass::Protocol, error)),
        Err(
            crate::DiscoveryError::Absent
            | crate::DiscoveryError::ReadyAbsent
            | crate::DiscoveryError::Stale(_),
        ) => Ok(None),
        Err(error) => Err(CommandFailure::caused_by(ExitClass::Discovery, error)),
    }
}

/// The first set environment variable that holds a key for `provider`.
pub(super) fn ambient_variable(
    provider: grapt_connections::catalog::KeyProvider,
) -> Result<Option<&'static str>, grapt_connections::catalog::CatalogError> {
    Ok(provider
        .environment_names()?
        .into_iter()
        .find(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty())))
}

/// The login commands that would connect a key already in this environment,
/// for a refusal that has no connection to use yet.
fn ambient_logins() -> Vec<String> {
    let Ok(integrations) = grapt_connections::catalog::integrations() else {
        return Vec::new();
    };
    integrations
        .iter()
        .filter_map(|integration| {
            let name = ambient_variable(integration.key?).ok()??;
            Some(format!("grapt login {} (uses {name})", integration.id))
        })
        .take(3)
        .collect()
}

/// The user's default profile, which must exist: a missing one is the
/// first sign-in still to come.
async fn default_root() -> Result<PathBuf, CommandFailure> {
    let root =
        crate::command::terminal::user_profile(|name| std::env::var_os(name)).ok_or_else(|| {
            CommandFailure::new(
                ExitClass::Usage,
                "default profile is unavailable; provide --service <root>".to_owned(),
            )
        })?;
    match tokio::fs::symlink_metadata(&root).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let detected = ambient_logins();
            let step = if detected.is_empty() {
                "connect one with grapt login <provider>, for example grapt login ollama or grapt login anthropic".to_owned()
            } else {
                format!("connect one with {}", detected.join(" or "))
            };
            return Err(CommandFailure::new(
                ExitClass::Usage,
                format!(
                    "no provider is connected yet (no profile at {}); {step}",
                    root.display()
                ),
            ));
        }
        Err(error) => {
            let message = format!("profile is unreadable: {:?}", error.kind());
            return Err(
                CommandFailure::caused_by(ExitClass::Discovery, error).with_message(message)
            );
        }
    }
    Ok(root)
}

/// How long a command that lost the profile's election waits, in total, for
/// the winner's service to finish starting: five seconds of starts, then time
/// for a probe begun then to finish its authenticated health check's connect,
/// write and read.
const BORROW_WINDOW: Duration =
    Duration::from_secs(5).saturating_add(grapt_service::HEALTH_PROBE_ALLOWANCE);
/// The first pause between discovery attempts; each later one doubles, up to
/// one second.
const BORROW_FIRST_WAIT: Duration = Duration::from_millis(100);

/// The winning service, once it answers within the window. The winner holds
/// the profile's lock before it writes its registration, then its ready
/// receipt, then answers health, so each of those gaps is a start in
/// progress and is asked again. Any other discovery error ends the wait, as
/// does the window, and the launch's own failure stands.
async fn borrow_winner(
    discovery: &ServiceDiscovery,
    limits: CliLimits,
) -> Option<Result<ApiClient, CommandFailure>> {
    let service = poll_ready(BORROW_WINDOW, || async {
        match discovery.discover().await {
            Ok(service) => Attempt::Ready(service),
            Err(error) if error.is_launch_pending() => Attempt::Pending,
            Err(_) => Attempt::Stop,
        }
    })
    .await?;
    Some(
        ApiClient::from_discovered(&service, limits)
            .map_err(|error| CommandFailure::caused_by(ExitClass::Protocol, error)),
    )
}

/// One readiness probe's outcome.
enum Attempt<T> {
    Ready(T),
    Pending,
    Stop,
}

/// Probe until ready, stopped or `window` has passed, with rising pauses
/// between probes. Every probe, the last included, is bounded by what is left
/// of the window: one still running at its end is abandoned, and an answer
/// that comes after it is not used.
async fn poll_ready<T, F, P>(window: Duration, mut probe: F) -> Option<T>
where
    F: FnMut() -> P,
    P: std::future::Future<Output = Attempt<T>>,
{
    let deadline = tokio::time::Instant::now() + window;
    let mut wait = BORROW_FIRST_WAIT;
    loop {
        let attempt = tokio::time::timeout_at(deadline, probe()).await.ok()?;
        let now = tokio::time::Instant::now();
        match attempt {
            Attempt::Ready(value) if now <= deadline => return Some(value),
            Attempt::Ready(_) | Attempt::Stop => return None,
            Attempt::Pending if now >= deadline => return None,
            Attempt::Pending => {}
        }
        tokio::time::sleep_until((now + wait).min(deadline)).await;
        // A probe begun at the deadline would still run its first,
        // synchronous step before its timeout is checked.
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        wait = (wait * 2).min(Duration::from_secs(1));
    }
}

/// The host's own server, else `grapt-server` beside the installed CLI, else
/// beside the absolute path it was started by, which differs when that is a
/// link. A relative start path is never resolved against the working directory.
pub(super) fn product_binary(host: &Host) -> Result<PathBuf, CommandFailure> {
    if let Some(product) = host.product_binary() {
        return Ok(product);
    }
    let binary = std::env::current_exe().map_err(|error| {
        CommandFailure::caused_by(ExitClass::Child, error)
            .with_message("CLI installation path is unavailable".into())
    })?;
    let invoked = std::env::args_os()
        .next()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let name = if cfg!(windows) {
        "grapt-server.exe"
    } else {
        "grapt-server"
    };
    [Some(binary), invoked]
        .into_iter()
        .flatten()
        .filter_map(|path| Some(path.parent()?.join(name)))
        .find(|product| product.is_file())
        .ok_or_else(|| {
            CommandFailure::new(
                ExitClass::Child,
                "grapt-server must be installed beside this command line; the installed grapt serves itself".into(),
            )
        })
}

/// How long shutdown waits, after the child is gone, for its last stderr to
/// reach the server log.
const STDERR_FINISH: Duration = Duration::from_secs(2);

pub(super) async fn close(client: &ApiClient) -> Result<(), Failure> {
    let Some(child) = client.take_embedded_child().await else {
        return Ok(());
    };
    let closed = stop(child).await;
    if let Some(forward) = client.take_stderr() {
        forward.finish(STDERR_FINISH).await;
    }
    closed
}

async fn stop(mut child: tokio::process::Child) -> Result<(), Failure> {
    drop(child.stdin.take());
    if let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(15), child.wait()).await {
        if status.success() {
            return Ok(());
        }
        return Err((
            ExitClass::Child,
            format!("connection service exited with {status}"),
        ));
    }
    let _stop = child.start_kill();
    tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .map_err(|_| {
            (
                ExitClass::Child,
                "connection service could not be reaped".into(),
            )
        })?
        .map_err(|_| {
            (
                ExitClass::Child,
                "connection service status is unavailable".into(),
            )
        })?;
    Err((
        ExitClass::Child,
        "connection service did not finish draining".into(),
    ))
}

#[cfg(test)]
mod readiness_tests;

#[cfg(test)]
mod tests;
