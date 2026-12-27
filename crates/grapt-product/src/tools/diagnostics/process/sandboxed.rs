//! Language servers start under the same OS sandbox plan as shell commands.
//! A server indexes untrusted repository code (build scripts, macros,
//! plugins), so it gets the shell's filesystem and network limits, never the
//! service's own authority.
use super::Launch;
use crate::tools::sandbox;
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

#[cfg(target_os = "linux")]
pub(super) type Pending = sandbox::posix::Pending;
#[cfg(windows)]
pub(super) type Pending = sandbox::windows::Pending;
/// No contained start exists where no backend does.
#[cfg(not(any(target_os = "linux", windows)))]
pub(super) enum Pending {}

#[cfg(not(any(target_os = "linux", windows)))]
impl Pending {
    pub(super) fn arguments(&self) -> [&std::ffi::OsStr; 0] {
        match *self {}
    }
}

/// The plan configuration selects for servers started in `root`. Where no
/// backend exists, an enabled sandbox refuses rather than runs uncontained.
pub(super) fn plan(root: &Path, service: &Path) -> Result<Option<sandbox::Plan>, ContainmentError> {
    let plan = sandbox::configured_plan(root, service)?;
    if cfg!(not(any(target_os = "linux", windows))) && plan.is_some() {
        return Err(ContainmentError::Unsupported);
    }
    // Language servers never inherit interactive shell network access.
    Ok(plan.map(sandbox::Plan::without_network))
}

/// The command that starts the sandbox helper with the server as its only
/// child. The helper begins before isolation, so it inherits no environment;
/// the server's environment travels in the authenticated policy handoff.
pub(super) fn helper(
    launch: &Launch,
    plan: &sandbox::Plan,
    lifetime_ms: u64,
) -> Result<(Command, Pending), ContainmentError> {
    let image = std::env::current_exe().map_err(ContainmentError::HelperImage)?;
    let mut command = Command::new(&image);
    let pending = prepare(launch, plan, lifetime_ms, &image, &mut command)?;
    command
        .args(pending.arguments())
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    Ok((command, pending))
}

#[cfg(target_os = "linux")]
fn prepare(
    launch: &Launch,
    plan: &sandbox::Plan,
    lifetime_ms: u64,
    _image: &Path,
    command: &mut Command,
) -> Result<Pending, ContainmentError> {
    let arguments: Vec<_> = launch.argv.iter().skip(1).map(Into::into).collect();
    let line = sandbox::posix::command_line(launch.program.as_os_str(), &arguments)?;
    command.current_dir(&launch.root);
    // A configured helper's own environment, with no file grants of its own.
    Ok(sandbox::posix::prepare(
        plan,
        line,
        launch.root.clone(),
        &launch.environment,
        &[],
        lifetime_ms,
    )?)
}

#[cfg(windows)]
fn prepare(
    launch: &Launch,
    plan: &sandbox::Plan,
    lifetime_ms: u64,
    image: &Path,
    command: &mut Command,
) -> Result<Pending, ContainmentError> {
    use sandbox::windows::{broker_directory, broker_environment, quote};
    let line = std::iter::once(launch.program.as_os_str())
        .chain(launch.argv.iter().skip(1).map(std::ffi::OsStr::new))
        .map(quote)
        .collect::<Result<Vec<_>, _>>()?
        .join(" ");
    command
        .current_dir(broker_directory(image)?)
        .envs(broker_environment());
    // A configured helper's own environment, with no file grants of its own.
    Ok(sandbox::windows::prepare(
        plan,
        line,
        launch.root.clone(),
        &launch.environment,
        &[],
        lifetime_ms,
    )?)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn prepare(
    _launch: &Launch,
    _plan: &sandbox::Plan,
    _lifetime_ms: u64,
    _image: &Path,
    _command: &mut Command,
) -> Result<Pending, ContainmentError> {
    Err(ContainmentError::Unsupported)
}

/// Wait for the helper's receipt that the server runs contained. No byte
/// reaches the server before the backend confirms its own enforcement.
pub(super) async fn confirm(pending: Pending, helper: Option<u32>) -> Result<(), ContainmentError> {
    #[cfg(any(target_os = "linux", windows))]
    {
        let helper = helper.ok_or(ContainmentError::HelperIdentity)?;
        pending
            .finish(helper)
            .await
            .map(drop)
            .map_err(ContainmentError::Start)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = helper;
        match pending {}
    }
}

/// Release the mount targets a Linux sandbox held once its server is gone.
pub(super) async fn settle(plan: &sandbox::Plan) -> Result<(), ContainmentError> {
    #[cfg(target_os = "linux")]
    {
        sandbox::posix::settle(plan)
            .await
            .map_err(ContainmentError::Settle)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = plan;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum ContainmentError {
    #[error("{0}")]
    Configuration(#[from] sandbox::EnablementError),
    #[error("language servers cannot yet run inside this platform's OS sandbox; no server ran, and diagnostics and the lsp tool stay unavailable here")]
    Unsupported,
    #[error("sandbox helper image unavailable")]
    HelperImage(#[source] std::io::Error),
    #[cfg(any(target_os = "linux", windows))]
    #[error("sandbox helper process identity is unavailable; no server ran")]
    HelperIdentity,
    #[cfg(any(target_os = "linux", windows))]
    #[error("language server sandbox did not start: {0}")]
    Start(#[source] sandbox::StartFailure),
    #[cfg(target_os = "linux")]
    #[error("{0}")]
    CommandLine(#[from] sandbox::posix::CommandLineError),
    #[cfg(target_os = "linux")]
    #[error("{0}")]
    Prepare(#[from] sandbox::posix::PrepareError),
    #[cfg(target_os = "linux")]
    #[error("{0}")]
    Settle(#[source] crate::process_control::SandboxSettleError),
    #[cfg(windows)]
    #[error("{0}")]
    Quote(#[from] sandbox::windows::QuoteError),
    #[cfg(windows)]
    #[error("{0}")]
    Windows(#[from] sandbox::windows::WindowsSandboxError),
}
