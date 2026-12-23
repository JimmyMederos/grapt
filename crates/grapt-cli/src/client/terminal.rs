//! Interactive process custody reuses the product's election, attributed
//! discovery and prompt drain. This client never elects a service or owns facts.

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use crate::command::terminal::{default_profile, ProfileSource, TerminalCommand};
use crate::{CommandFailure, ServiceDiscovery};

mod attached;
mod control {
    //! Holding the private pipe separates observing exit from requesting exit.

    use tokio::process::{Child, ChildStdin};

    pub(super) fn retain(child: &mut Child) -> Result<ChildStdin, &'static str> {
        child
            .stdin
            .take()
            .ok_or("owned product control pipe is absent")
    }

    /// Cancellation drops this future and releases the private pipe. While the
    /// observer is pending, waiting for exit must retain it instead of sending EOF.
    pub(super) async fn observe(
        child: &mut Child,
        control: ChildStdin,
    ) -> std::io::Result<std::process::ExitStatus> {
        let status = child.wait().await;
        drop(control);
        status
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::{Read, Write};
        use std::process::Stdio;
        use std::time::Duration;
        use tokio::io::AsyncReadExt;
        use tokio::process::Command;

        #[test]
        #[ignore = "private child process fixture; only the custody witness invokes it"]
        fn owned_product_control_child_fixture() -> Result<(), String> {
            if std::env::var("GRAPT_FRC_CONTROL_CHILD").as_deref() != Ok("read-eof") {
                return Err("private control fixture authority is absent".into());
            }
            println!("FRC_CONTROL_READY");
            std::io::stdout()
                .flush()
                .map_err(|error| error.to_string())?;
            let count = std::io::stdin()
                .lock()
                .read(&mut [0; 1])
                .map_err(|error| error.to_string())?;
            assert_eq!(count, 0, "private control fixture expected only EOF");
            println!("FRC_CONTROL_EOF_SETTLED");
            Ok(())
        }

        #[tokio::test]
        async fn frc_product_control_survives_exit_observation_until_coding_ends(
        ) -> Result<(), String> {
            let executable = std::env::current_exe().map_err(|error| error.to_string())?;
            let mut child = Command::new(executable)
                .args([
                    "--exact",
                    "client::terminal::control::tests::owned_product_control_child_fixture",
                    "--ignored",
                    "--nocapture",
                ])
                .env("GRAPT_FRC_CONTROL_CHILD", "read-eof")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|error| error.to_string())?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or("control child output is absent")?;
            let mut readiness = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), async {
                for _ in 0..2_048 {
                    let mut chunk = [0; 128];
                    let count = stdout
                        .read(&mut chunk)
                        .await
                        .map_err(|error| error.to_string())?;
                    if readiness.len() + count > 2_048 {
                        return Err("private control readiness exceeded its byte bound".into());
                    }
                    readiness.extend_from_slice(&chunk[..count]);
                    if readiness
                        .windows(17)
                        .any(|bytes| bytes == b"FRC_CONTROL_READY")
                    {
                        return Ok::<(), String>(());
                    }
                    if count == 0 {
                        break;
                    }
                }
                Err("private control readiness is absent or exceeds its bound".into())
            })
            .await
            .map_err(|_| "private control readiness timed out")??;
            let control = retain(&mut child)?;
            let early =
                tokio::time::timeout(Duration::from_secs(2), observe(&mut child, control)).await;
            let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .map_err(|_| "control child did not settle after EOF")?
                .map_err(|error| error.to_string())?;
            let mut bytes = Vec::new();
            tokio::time::timeout(
                Duration::from_secs(1),
                stdout.take(2_049).read_to_end(&mut bytes),
            )
            .await
            .map_err(|_| "control child evidence did not settle")?
            .map_err(|error| error.to_string())?;
            assert!(
                early.is_err(),
                "exit observation closed the owned product control pipe"
            );
            assert!(status.success(), "private control child failed");
            assert!(
                bytes.len() <= 2_048
                    && bytes
                        .windows(23)
                        .any(|window| window == b"FRC_CONTROL_EOF_SETTLED"),
                "private control EOF evidence is absent"
            );
            Ok(())
        }
    }
}
mod feedback;
mod first_run {
    //! A fresh profile enters the native TUI before asking for provider credentials.
    //! Initialization and credential storage remain owned by the engine.
    use std::{io::IsTerminal, path::Path};

    pub(super) fn interactive() -> bool {
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
    }

    pub(super) async fn create_profile(
        product: &Path,
        profile: &Path,
    ) -> Result<(), super::ProfileSetupError> {
        super::create_profile_parent(profile)?;
        super::initialize_profile(product, profile, None).await
    }
}
mod hosted;
pub use hosted::{HostedTerminal, TerminalHost, TerminalStart};
mod profile_trust;
mod ready;
mod secret_input;
mod selection;
#[cfg(test)]
mod supervise_attached_tests;

/// Share the established hidden terminal reader with the login operator.
pub(crate) fn read_api_key(permits_empty: bool) -> Result<String, ApiKeyInputError> {
    let prompt = if permits_empty {
        "API key (hidden; Enter for no key): "
    } else {
        "API key (hidden): "
    };
    secret_input::read_secret(prompt, permits_empty).map_err(ApiKeyInputError)
}

#[derive(Debug, thiserror::Error)]
#[error("{}", .0.to_string().replace("; nothing was created", ""))]
pub(crate) struct ApiKeyInputError(#[source] secret_input::SecretInputError);

const PRODUCT_DRAIN: Duration = Duration::from_secs(20);
const REAP: Duration = Duration::from_secs(5);

pub async fn run<F, Fut>(
    command: TerminalCommand,
    host: &dyn TerminalHost,
    on_authorized: F,
) -> Result<u8, CommandFailure>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let binary = std::env::current_exe()
        .map_err(|_| "cannot locate the extracted installation".to_owned())?;
    let directory = binary
        .parent()
        .ok_or("the installation has no binary directory")?;
    // A host serving the product verbs itself sets profiles up; the
    // standalone command line runs the server installed beside it.
    let product = host
        .product_binary()
        .unwrap_or_else(|| sibling(directory, "grapt-server"));
    run_with_binaries(
        command,
        &product,
        &sibling(directory, "grapt-tui"),
        host,
        on_authorized,
    )
    .await
}

/// `grapt tui`: open the interface with its own `arguments`.
pub async fn interface(
    arguments: Vec<std::ffi::OsString>,
    host: &dyn TerminalHost,
) -> Result<u8, CommandFailure> {
    attached::direct(arguments, host).await
}

fn sibling(directory: &Path, name: &str) -> PathBuf {
    directory.join(if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    })
}

async fn run_with_binaries<F, Fut>(
    command: TerminalCommand,
    product: &Path,
    terminal: &Path,
    host: &dyn TerminalHost,
    on_authorized: F,
) -> Result<u8, CommandFailure>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let command = without_placeholder(command, host)?;
    let profile = command.profile.clone();
    run_with_binaries_inner(command, product, terminal, host, on_authorized)
        .await
        .map_err(|error| {
            let message = crate::server_log::failure(&profile, error.to_string());
            error.with_message(message)
        })
}

/// A sandboxed command in another window holds a missing `.grapt` with an
/// empty directory while it runs. That is no profile to trust: choose again.
fn without_placeholder(
    mut command: TerminalCommand,
    host: &dyn TerminalHost,
) -> Result<TerminalCommand, CommandFailure> {
    let placeholder = |path: &Path| host.placeholder(path);
    if command.profile_source == ProfileSource::RepositoryDefault && placeholder(&command.profile) {
        let user = command.user_profile.clone();
        (command.profile, command.profile_source) =
            default_profile(&command.repository, user, &placeholder)
                .map_err(|error| CommandFailure::caused_by(crate::ExitClass::Usage, error))?;
    }
    Ok(command)
}

async fn run_with_binaries_inner<F, Fut>(
    command: TerminalCommand,
    product: &Path,
    terminal: &Path,
    host: &dyn TerminalHost,
    on_authorized: F,
) -> Result<u8, CommandFailure>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let repository = std::fs::canonicalize(&command.repository).map_err(|error| {
        format!(
            "repository cannot be opened: {:?}; choose a readable directory",
            error.kind()
        )
    })?;
    if !repository.is_dir() {
        return Err("repository must be a directory".into());
    }
    let directory = repository
        .to_str()
        .ok_or("repository must be a UTF-8 path")?;
    let approval = match profile_trust::authorize(&command, &repository)
        .map_err(|error| CommandFailure::caused_by(crate::ExitClass::Usage, error))?
    {
        profile_trust::Authorization::Revoked => return Ok(0),
        profile_trust::Authorization::Launch(approval) => approval,
    };
    // Only a trusted profile may lead this process to run another program.
    let finish_authorized = on_authorized();
    let result = launch(command, product, terminal, host, directory, approval).await;
    finish_authorized.await;
    result
}

/// Open the interface on an authorized profile.
async fn launch(
    command: TerminalCommand,
    product: &Path,
    terminal: &Path,
    host: &dyn TerminalHost,
    directory: &str,
    approval: Option<String>,
) -> Result<u8, CommandFailure> {
    prepare_profile(&command, product).await?;
    let discovery = ServiceDiscovery::try_new(&command.profile, env!("CARGO_PKG_VERSION"))
        .map_err(|error| error.to_string())?;
    match discovery.discover().await {
        Ok(ready) => return attached::run(&command, terminal, directory, ready, host).await,
        // The product's election still decides whether a stale registration
        // can be replaced. A client never removes or repairs it itself. A
        // registration without its ready receipt is an owner that stopped
        // between retiring the two, or one still publishing; election tells.
        Err(
            crate::DiscoveryError::Absent
            | crate::DiscoveryError::ReadyAbsent
            | crate::DiscoveryError::Stale(_),
        ) => {}
        Err(error) => return Err(error.to_string().into()),
    }
    let start = TerminalStart {
        profile: command.profile.clone(),
        approval,
    };
    if let Some(hosted) = host.terminal(&start) {
        return hosted::run(&command, directory, hosted).await;
    }
    // Held until the product is ready, and so holds its own shared guard.
    let server = crate::installation::server_launch(product)
        .map_err(|error| CommandFailure::caused_by(crate::ExitClass::Usage, error))?;
    let launch = crate::discovery::MigrationLaunch::mint()
        .map_err(|error| CommandFailure::caused_by(crate::ExitClass::Usage, error))?;
    let mut child =
        spawn_product(server.binary(), &command.profile, start.approval, &launch).await?;
    let pid = match child.id() {
        Some(pid) => pid,
        None => {
            force_reap(&mut child).await.map_err(cleanup_failure)?;
            return Err("product started without an observable process identity".into());
        }
    };
    let ready = ready::start(&mut child, &discovery, pid, Some(&launch)).await;
    drop(server);
    let ready = ready.map_err(|error| CommandFailure::caused_by(crate::ExitClass::Usage, error))?;
    // Keep the receipt pipe open: the product writes its bounded final receipt
    // during drain. Closing it early would turn a clean shutdown into a broken pipe.
    let health = match ready.product_health().and_then(|health| {
        health
            .encoded()
            .map_err(|_| crate::DiscoveryError::ReadyMismatch)
    }) {
        Ok(health) => health,
        Err(error) => {
            drain(&mut child).await.map_err(cleanup_failure)?;
            return Err(error.to_string().into());
        }
    };
    println!(
        "{}",
        crate::operator_text::opening_repository(directory, cfg!(windows))
    );
    let arguments = match selection::attached_arguments(&command, directory, &health, &ready).await
    {
        Ok(arguments) => arguments,
        Err(error) => {
            drain(&mut child).await.map_err(cleanup_failure)?;
            return Err(error);
        }
    };
    if let Some(attached) = host.attached(arguments.clone()) {
        return supervise_attached(child, attached).await;
    }
    let ui = match Command::new(terminal)
        .args(arguments)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(ui) => ui,
        Err(error) => {
            drain(&mut child).await.map_err(cleanup_failure)?;
            return Err(format!(
                "terminal cannot start: {:?}; extract grapt-tui beside grapt",
                error.kind()
            )
            .into());
        }
    };
    supervise(child, ui).await
}

async fn prepare_profile(command: &TerminalCommand, product: &Path) -> Result<(), CommandFailure> {
    if let Some(source) = &command.setup {
        create_profile_parent(&command.profile).map_err(ProfileSetupError::into_command_failure)?;
        initialize_profile(product, &command.profile, Some(source))
            .await
            .map_err(ProfileSetupError::into_command_failure)?;
    } else if std::fs::symlink_metadata(&command.profile)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        && first_run::interactive()
    {
        first_run::create_profile(product, &command.profile)
            .await
            .map_err(ProfileSetupError::into_command_failure)?;
    }
    match std::fs::symlink_metadata(&command.profile) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err("profile must be a real directory; choose a supported profile path".into());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "No profile is configured at {}. Run grapt code in a terminal to connect a provider, or grapt code --setup <account-directory> to import an existing account",
                command.profile.display()
            ).into());
        }
        Err(error) => {
            return Err(format!(
                "profile is unreadable: {:?}; repair access before coding",
                error.kind()
            )
            .into());
        }
    }
    // Configuration discovery/precedence belongs to PlatformOwner. A missing
    // local grapt.jsonc may legitimately inherit a configured ancestor.
    for file in ["service.conf", "basic.credential"] {
        let path = command.profile.join(file);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(
                    format!("profile {file} must be a regular file; repair the profile").into(),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "profile {file} is missing; repair this profile or use --setup with an unused profile directory"
                ).into());
            }
            Err(error) => {
                return Err(format!(
                    "profile {file} is unreadable: {:?}; repair access before coding",
                    error.kind()
                )
                .into());
            }
        }
    }
    Ok(())
}

async fn spawn_product(
    product: &Path,
    profile: &Path,
    approval: Option<String>,
    migration: &crate::discovery::MigrationLaunch,
) -> Result<Child, CommandFailure> {
    crate::client::chatgpt::renew_before_start(profile)
        .await
        .map_err(|error| CommandFailure::caused_by(crate::ExitClass::Usage, error))?;
    let stderr = crate::server_log::open(profile)
        .map_err(|error| format!("server log cannot be opened: {error}"))?;
    let mut launch = Command::new(product);
    grapt_service::launcher_environment::scrub(launch.as_std_mut());
    launch.env(migration.name(), migration.as_str());
    if let Some(approval) = approval {
        launch
            .arg("serve-terminal")
            .arg("--profile-approval")
            .arg(approval);
    } else {
        launch.arg("serve-terminal");
    }
    launch
        .arg("--service")
        .arg(profile)
        .arg("--port")
        .arg("0")
        .arg("--notify-ready")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            format!(
                "product cannot start: {:?}; extract all installation binaries together",
                error.kind()
            )
        })
        .map_err(Into::into)
}

async fn supervise_attached(
    mut child: Child,
    attached: impl std::future::Future<Output = Result<u8, crate::HostFailure>>,
) -> Result<u8, CommandFailure> {
    let control = match control::retain(&mut child) {
        Ok(control) => control,
        Err(error) => {
            if let Err(cleanup) = force_reap(&mut child).await {
                return Err(preserved_refusal_with_cleanup_error(error, &cleanup).into());
            }
            return Err(error.into());
        }
    };
    let status = attached.await;
    // Observe premature product exit before dropping the control pipe sends EOF.
    let early_exit = child.try_wait();
    drop(control);
    match early_exit {
        Ok(Some(product_status)) => {
            let early = format!(
                "product exited during coding ({product_status}); restart to resume durable history"
            );
            return match status {
                Ok(_) => Err(early.into()),
                Err(failure) => {
                    let refusal = hosted::refusal(failure);
                    let message =
                        preserved_refusal_with_cleanup_error(&refusal.to_string(), &early);
                    Err(refusal.with_message(message))
                }
            };
        }
        Err(wait_error) => {
            let wait_msg = format!("product exit is unreadable: {:?}", wait_error.kind());
            let detail = match force_reap(&mut child).await {
                Ok(()) => wait_msg,
                Err(cleanup) => preserved_refusal_with_cleanup_error(&wait_msg, &cleanup),
            };
            return match status {
                Ok(_) => Err(detail.into()),
                Err(failure) => {
                    let refusal = hosted::refusal(failure);
                    let message =
                        preserved_refusal_with_cleanup_error(&refusal.to_string(), &detail);
                    Err(refusal.with_message(message))
                }
            };
        }
        Ok(None) => {}
    }
    match (status, drain(&mut child).await) {
        (Ok(code), Ok(product_status)) => {
            if !product_status.success() {
                return Err(format!(
                    "product drain failed ({product_status}); restart to reconcile durable history"
                )
                .into());
            }
            Ok(code)
        }
        (Ok(_), Err(cleanup)) => Err(cleanup.into_command_failure()),
        (Err(failure), Ok(product_status)) => {
            let refusal = hosted::refusal(failure);
            if !product_status.success() {
                let drain_msg = format!(
                    "product drain failed ({product_status}); restart to reconcile durable history"
                );
                let message =
                    preserved_refusal_with_cleanup_error(&refusal.to_string(), &drain_msg);
                return Err(refusal.with_message(message));
            }
            Err(refusal)
        }
        (Err(failure), Err(cleanup)) => {
            let refusal = hosted::refusal(failure);
            let message = preserved_refusal_with_cleanup_error(&refusal.to_string(), &cleanup);
            Err(refusal.with_message(message))
        }
    }
}

async fn supervise(mut child: Child, mut ui: Child) -> Result<u8, CommandFailure> {
    // Tokio Child::wait closes its own stdin before polling for exit. Hold
    // this private control pipe separately so observing loss cannot SEND EOF.
    let control = match control::retain(&mut child) {
        Ok(control) => control,
        Err(error) => {
            let product_cleanup = force_reap(&mut child).await;
            let terminal_cleanup = finish_terminal(&mut ui).await;
            product_cleanup.map_err(ChildCleanupError::into_command_failure)?;
            terminal_cleanup.map_err(ChildCleanupError::into_command_failure)?;
            return Err(error.into());
        }
    };
    enum End {
        Terminal(Result<ExitStatus, std::io::Error>),
        Product(Result<ExitStatus, std::io::Error>),
        Cancel(Result<(), std::io::Error>),
    }
    let end = tokio::select! {
        status = ui.wait() => End::Terminal(status),
        status = control::observe(&mut child, control) => End::Product(status),
        signal = tokio::signal::ctrl_c() => End::Cancel(signal),
    };
    match end {
        End::Terminal(status) => {
            let product_status = drain(&mut child)
                .await
                .map_err(ChildCleanupError::into_command_failure)?;
            let status = status
                .map_err(|error| format!("terminal exit is unreadable: {:?}", error.kind()))?;
            if !product_status.success() {
                return Err(format!(
                    "product drain failed ({product_status}); restart to reconcile durable history"
                )
                .into());
            }
            Ok(if status.success() { 0 } else { 1 })
        }
        End::Product(status) => {
            // Give the real TUI time to report loss and restore its terminal.
            finish_terminal(&mut ui)
                .await
                .map_err(ChildCleanupError::into_command_failure)?;
            let status = status
                .map_err(|error| format!("product exit is unreadable: {:?}", error.kind()))?;
            Err(format!(
                "product exited during coding ({status}); restart to resume durable history"
            )
            .into())
        }
        End::Cancel(signal) => {
            let product_cleanup = drain(&mut child).await;
            let terminal_cleanup = finish_terminal(&mut ui).await;
            product_cleanup.map_err(ChildCleanupError::into_command_failure)?;
            terminal_cleanup.map_err(ChildCleanupError::into_command_failure)?;
            signal.map_err(|error| format!("cancellation observer failed: {:?}", error.kind()))?;
            Ok(130)
        }
    }
}

const TERMINAL_WINDOW: &str =
    "product did not publish its own readiness within the launch allowance";

/// Appends a cleanup failure without losing the original refusal.
fn preserved_refusal_with_cleanup_error(
    refusal: &str,
    cleanup_error: &dyn std::fmt::Display,
) -> String {
    format!("{refusal}; exact-child cleanup also failed: {cleanup_error}")
}

fn startup_feedback(child_pid: u32, error: &crate::ReadinessWait) -> String {
    match error {
        crate::ReadinessWait::Child(reason) => format!("product startup failed: {reason}"),
        crate::ReadinessWait::StatusFailed(reason) => format!("product startup failed: {reason}"),
        crate::ReadinessWait::Discovery(reason) => format!(
            "product startup attribution failed: {reason}; repair the profile before trying again"
        ),
        crate::ReadinessWait::Window(observation) => format!(
            "{}; check the installation and profile before trying again",
            crate::discovery::window_refusal(TERMINAL_WINDOW, child_pid, observation)
        ),
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProfileSetupError {
    #[error("profile directory {} cannot be created: {:?}; name another with --profile", path.display(), source.kind())]
    Parent {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("setup cannot start {}: {:?}; reinstall grapt and run it from where it was installed", product.display(), source.kind())]
    Spawn {
        product: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("setup feedback pipe is absent")]
    MissingFeedback,
    #[error("setup feedback is unreadable")]
    ReadFeedback(#[source] std::io::Error),
    #[error("setup feedback exceeded its bound")]
    FeedbackTooLarge,
    #[error("setup exit is unreadable")]
    Wait(#[source] std::io::Error),
    #[error("setup feedback is invalid")]
    InvalidFeedback(#[source] std::str::Utf8Error),
    #[error("{}; existing account inputs were not changed; preserve any partial new profile", .0.trim())]
    Refused(String),
    #[error("setup cancellation observer failed")]
    CancelSignal(#[source] std::io::Error),
    #[error("setup cancelled; preserve any partial new profile and choose another directory")]
    Cancelled,
    #[error("setup exceeded its allowance; preserve any partial new profile and choose another directory")]
    TimedOut(#[source] tokio::time::error::Elapsed),
    #[error(transparent)]
    Cleanup(#[from] ChildCleanupError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ChildCleanupError {
    #[error("owned product exit is unreadable: {:?}", .0.kind())]
    ProductWait(#[source] std::io::Error),
    #[error("terminal exit is unreadable: {:?}", .0.kind())]
    TerminalWait(#[source] std::io::Error),
    #[error("product exceeded its drain allowance and was reaped; restart to reconcile interrupted work")]
    DrainTimedOut(#[source] tokio::time::error::Elapsed),
    #[error("terminal exceeded its exit allowance and was reaped; restore terminal settings before restarting")]
    TerminalTimedOut(#[source] tokio::time::error::Elapsed),
    #[error("owned process termination failed: {:?}", .0.kind())]
    Kill(#[source] std::io::Error),
    #[error("owned process could not be reaped within its allowance")]
    ReapTimedOut(#[source] tokio::time::error::Elapsed),
    #[error("owned process exit is unreadable: {:?}", .0.kind())]
    Wait(#[source] std::io::Error),
}

impl ProfileSetupError {
    fn into_command_failure(self) -> CommandFailure {
        CommandFailure::caused_by(crate::ExitClass::Usage, self)
    }
}

impl ChildCleanupError {
    pub(super) fn into_command_failure(self) -> CommandFailure {
        CommandFailure::caused_by(crate::ExitClass::Usage, self)
    }
}

fn cleanup_failure(error: ChildCleanupError) -> CommandFailure {
    error.into_command_failure()
}

/// Setup creates the profile itself, but the user configuration directory it
/// lives in may not exist yet on a fresh machine. It is private to the user.
pub(crate) fn create_profile_parent(profile: &Path) -> Result<(), ProfileSetupError> {
    let Some(parent) = profile.parent() else {
        return Ok(());
    };
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(parent)
        .map_err(|source| ProfileSetupError::Parent {
            path: parent.to_path_buf(),
            source,
        })
}

async fn initialize_profile(
    product: &Path,
    profile: &Path,
    source: Option<&Path>,
) -> Result<(), ProfileSetupError> {
    let mut command = Command::new(product);
    grapt_service::launcher_environment::scrub(command.as_std_mut());
    command.arg("init-profile").arg("--service").arg(profile);
    if let Some(source) = source {
        command.arg("--from").arg(source);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| ProfileSetupError::Spawn {
            product: product.to_path_buf(),
            source,
        })?;
    let result = tokio::select! {
        result = tokio::time::timeout(PRODUCT_DRAIN, async {
        let stderr = child.stderr.take().ok_or(ProfileSetupError::MissingFeedback)?;
        let mut bytes = Vec::new();
        stderr
            .take(8_193)
            .read_to_end(&mut bytes)
            .await
            .map_err(ProfileSetupError::ReadFeedback)?;
        if bytes.len() > 8_192 {
            return Err(ProfileSetupError::FeedbackTooLarge);
        }
        let status = child.wait().await.map_err(ProfileSetupError::Wait)?;
        if !status.success() {
            let feedback = String::from_utf8(bytes)
                .map_err(|error| ProfileSetupError::InvalidFeedback(error.utf8_error()))?;
            return Err(ProfileSetupError::Refused(feedback));
        }
        Ok(())
        }) => result,
        signal = tokio::signal::ctrl_c() => {
            force_reap(&mut child).await?;
            signal.map_err(ProfileSetupError::CancelSignal)?;
            return Err(ProfileSetupError::Cancelled);
        }
    };
    match result {
        Ok(Ok(())) => {
            if source.is_some() {
                println!("Existing account configured in {}", profile.display());
            } else {
                println!("Profile created. Connect a provider inside Grapt.");
            }
            Ok(())
        }
        Ok(Err(error)) => {
            force_reap(&mut child).await?;
            Err(error)
        }
        Err(error) => {
            force_reap(&mut child).await?;
            Err(ProfileSetupError::TimedOut(error))
        }
    }
}

async fn drain(child: &mut Child) -> Result<ExitStatus, ChildCleanupError> {
    // EOF is sent only to our child's private pipe, never to an incumbent.
    drop(child.stdin.take());
    match tokio::time::timeout(PRODUCT_DRAIN, child.wait()).await {
        Ok(status) => status.map_err(ChildCleanupError::ProductWait),
        Err(error) => {
            force_reap(child).await?;
            Err(ChildCleanupError::DrainTimedOut(error))
        }
    }
}

async fn finish_terminal(child: &mut Child) -> Result<(), ChildCleanupError> {
    match tokio::time::timeout(PRODUCT_DRAIN, child.wait()).await {
        Ok(status) => {
            status.map_err(ChildCleanupError::TerminalWait)?;
            Ok(())
        }
        Err(error) => {
            force_reap(child).await?;
            Err(ChildCleanupError::TerminalTimedOut(error))
        }
    }
}

async fn force_reap(child: &mut Child) -> Result<(), ChildCleanupError> {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return Ok(());
    }
    child.start_kill().map_err(ChildCleanupError::Kill)?;
    tokio::time::timeout(REAP, child.wait())
        .await
        .map_err(ChildCleanupError::ReapTimedOut)?
        .map_err(ChildCleanupError::Wait)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{preserved_refusal_with_cleanup_error, startup_feedback};
    use crate::{DiscoveryError, LaunchWindowObservation, ReadinessWait};

    #[test]
    fn terminal_launch_forwards_only_explicit_trust_without_changing_profile_or_health() {
        use std::path::Path;
        for preset in [
            None,
            Some("inspect"),
            Some("author"),
            Some("maintainer"),
            Some("bypass"),
        ] {
            let args: Vec<_> = super::selection::interface_arguments(
                Path::new("profile"),
                "repository",
                Some("pinned-health"),
                preset,
                Some("high"),
                None,
            )
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
            let mut expected = vec![
                "--service",
                "profile",
                "--directory",
                "repository",
                "--expect-health",
                "pinned-health",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
            if let Some(preset) = preset {
                expected.push(if preset == "bypass" {
                    "--dangerously-bypass-permissions".to_owned()
                } else {
                    format!("--{preset}")
                });
            }
            expected.extend(["--reasoning-effort".to_owned(), "high".to_owned()]);
            assert_eq!(args, expected);
        }
    }

    /// One run of the file-capture witness in its own scratch directory. The
    /// refusal is returned rather than asserted so the fork-load witness can
    /// tell an `ExecutableFileBusy` start apart from any other failure.
    #[cfg(unix)]
    async fn file_capture_once() -> Result<(), String> {
        let root =
            crate::testfs::ScratchDir::new("terminal-log").map_err(|error| error.to_string())?;
        file_capture_in(&root).await
    }

    #[cfg(unix)]
    async fn file_capture_in(root: &std::path::Path) -> Result<(), String> {
        let fixture = |result: std::io::Result<()>| result.map_err(|error| error.to_string());
        fixture(std::fs::write(root.join("service.conf"), b"fixture"))?;
        fixture(std::fs::write(
            root.join("basic.credential"),
            b"fixture:inert",
        ))?;
        let product = root.join("product");
        fixture(crate::testfs::write_executable(
            &product,
            b"#!/bin/sh\necho terminal-server-diagnostic >&2\necho '{\"schema\":\"grapt.product.launch.v1\",\"outcome\":\"refused\",\"reason\":\"fixture startup refusal\"}'\nexit 3\n",
        ))?;
        let command = super::TerminalCommand {
            profile: root.to_path_buf(),
            profile_source: crate::command::terminal::ProfileSource::Explicit,
            user_profile: None,
            profile_trust: Default::default(),
            repository: root.to_path_buf(),
            setup: None,
            preset: None,
            reasoning_effort: None,
            selection: Default::default(),
            session: None,
        };
        let outcome = super::run_with_binaries(
            command,
            &product,
            &root.join("unused-tui"),
            &crate::Host::standalone(),
            || async {},
        )
        .await;
        let message = outcome.err().ok_or("stub server must refuse")?.to_string();
        if !message.contains("fixture startup refusal") {
            return Err(format!("stdout refusal receipt was lost: {message}"));
        }
        if !message.contains(&format!(
            "server log: {}",
            root.join("logs/server.log").display()
        )) {
            return Err(format!("the server log is not named: {message}"));
        }
        let bytes =
            std::fs::read(root.join("logs/server.log")).map_err(|error| error.to_string())?;
        if bytes != b"terminal-server-diagnostic\n" {
            return Err(format!(
                "server log holds {:?}",
                String::from_utf8_lossy(&bytes)
            ));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_server_stderr_and_refusal_receipt_survive_file_capture() -> Result<(), String>
    {
        file_capture_once().await
    }

    /// The iteration count the fork-load stress witness runs. An explicit
    /// value is validated: a count of zero would let the witness pass while
    /// capturing nothing, and an unbounded count could pin a shared machine.
    #[cfg(unix)]
    fn fork_load_iterations(explicit: Option<String>) -> Result<usize, String> {
        const DEFAULT: usize = 50;
        const MAX: usize = 1_000;
        let Some(raw) = explicit else {
            return Ok(DEFAULT);
        };
        let value = raw
            .parse::<usize>()
            .map_err(|_| format!("GRAPT_FORK_LOAD_ITERATIONS={raw:?} is not a positive integer"))?;
        if value == 0 {
            return Err(
                "GRAPT_FORK_LOAD_ITERATIONS=0 runs no capture at all; the witness would prove nothing"
                    .to_owned(),
            );
        }
        if value > MAX {
            return Err(format!(
                "GRAPT_FORK_LOAD_ITERATIONS={value} exceeds the bound of {MAX}; lower the count"
            ));
        }
        Ok(value)
    }

    /// Guard rows for the stress count: zero, invalid and out-of-range values
    /// are refused loudly so the fork-load witness can never pass while
    /// capturing nothing.
    #[cfg(unix)]
    #[test]
    fn fork_load_iterations_rejects_zero_invalid_and_out_of_range_counts() {
        assert_eq!(fork_load_iterations(None), Ok(50));
        assert_eq!(fork_load_iterations(Some("1".to_owned())), Ok(1));
        assert_eq!(fork_load_iterations(Some("500".to_owned())), Ok(500));
        assert_eq!(fork_load_iterations(Some("1000".to_owned())), Ok(1_000));
        for rejected in ["0", "-1", "not-a-count", "1001"] {
            assert!(
                fork_load_iterations(Some(rejected.to_owned())).is_err(),
                "{rejected:?} must be refused"
            );
        }
    }

    /// The ETXTBSY flake's witness: the file-capture run, repeated while
    /// other threads keep forking, as the parallel test suite does. A fork
    /// taken while the fixture's write handle is open keeps a copy of the
    /// handle in the child's own table until that child execs, and a spawn
    /// of the file inside that interval fails with `ExecutableFileBusy`
    /// (ETXTBSY). Ignored by default; run with `--ignored` and optionally
    /// `GRAPT_FORK_LOAD_ITERATIONS` (default 50; values are validated to
    /// 1..=1000).
    #[cfg(unix)]
    #[ignore = "stress witness for the ETXTBSY race; run explicitly"]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn file_capture_survives_parallel_fork_load() -> Result<(), String> {
        let iterations = fork_load_iterations(std::env::var("GRAPT_FORK_LOAD_ITERATIONS").ok())?;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let forker_failures = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let forkers: Vec<_> = (0..8)
            .map(|_| {
                let stop = std::sync::Arc::clone(&stop);
                let forker_failures = std::sync::Arc::clone(&forker_failures);
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        if std::process::Command::new("/bin/true").status().is_err() {
                            forker_failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect();
        let mut busy = 0usize;
        let mut other = Vec::new();
        for _ in 0..iterations {
            match file_capture_once().await {
                Ok(()) => {}
                Err(reason) if reason.contains("ExecutableFileBusy") => busy += 1,
                Err(reason) => other.push(reason),
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for forker in forkers {
            let _joined = forker.join();
        }
        let forker_failures = forker_failures.load(std::sync::atomic::Ordering::Relaxed);
        println!(
            "fork-load iterations={iterations} executable_busy={busy} other_failures={} forker_failures={forker_failures}",
            other.len()
        );
        if busy == 0 && other.is_empty() && forker_failures == 0 {
            Ok(())
        } else {
            Err(format!(
                "{busy} of {iterations} runs hit ExecutableFileBusy; other failures: {other:?}; fork workers failed {forker_failures} spawns, so the load itself was not real"
            ))
        }
    }

    #[test]
    fn frc_startup_feedback_distinguishes_exit_unreadable_and_no_readiness() {
        let exited = startup_feedback(4242, &ReadinessWait::Child("product exited (2)".into()));
        let unreadable = startup_feedback(
            4242,
            &ReadinessWait::Discovery(DiscoveryError::Unreadable {
                path: "profile/serve-ready.json".into(),
                kind: std::io::ErrorKind::PermissionDenied,
            }),
        );
        let no_readiness = startup_feedback(
            4242,
            &ReadinessWait::Window(LaunchWindowObservation::for_test(
                12,
                Some(DiscoveryError::ReadyAbsent),
            )),
        );
        let unknown_state = startup_feedback(
            4242,
            &ReadinessWait::StatusFailed("product state is unreadable: UnexpectedEof".into()),
        );
        assert!(exited.contains("exited (2)"));
        assert!(unreadable.contains("unreadable"));
        assert!(unreadable.contains("PermissionDenied"));
        assert!(no_readiness.contains("process 4242 alive"));
        assert!(no_readiness.contains("did not publish its own readiness"));
        assert!(no_readiness.contains("12 polls"));
        assert!(no_readiness.contains("service ready receipt is absent"));
        assert!(unknown_state.contains("product state is unreadable"));
        assert_ne!(exited, unreadable);
    }

    #[test]
    fn frc_status_failed_cleanup_failure_preserves_the_original_refusal() {
        let refusal = "product startup failed: product state is unreadable: UnexpectedEof";
        let combined =
            preserved_refusal_with_cleanup_error(refusal, &"it was not reaped: kill refused");
        assert!(combined.starts_with(refusal));
        assert!(
            combined.ends_with("exact-child cleanup also failed: it was not reaped: kill refused")
        );
        assert_ne!(combined, refusal);
    }
}
