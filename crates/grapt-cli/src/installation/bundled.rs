//! Dispatch the separately licensed runtime selected by the installation guard.
use crate::installation::{error::PackageError, InstallationError};
use grapt_service::installation::{prefix_of_binary, PrefixGuard};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{io, package, transition};

pub async fn run(arguments: &[OsString]) -> Result<i32, InstallationError> {
    if arguments.len() > 256
        || arguments.iter().map(|value| value.len()).sum::<usize>() > 256 * 1024
    {
        return Err(PackageError::BundledCommandTooLarge.into());
    }
    let binary = std::env::current_exe().map_err(PackageError::io("launcher cannot be located"))?;
    let (root, _guard) = selected(&binary)?;
    let entry = package::bundled_entry(&root)?;
    // Keep the selected physical entry leased until its process exits. The
    // selected guard prevents prune from retiring the runtime while it runs.
    let _entry = io::regular(&entry)?;
    #[cfg(target_os = "linux")]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(InstallationError::InterruptListenerStart)?;
    #[cfg(windows)]
    let mut interrupt =
        tokio::signal::windows::ctrl_c().map_err(InstallationError::InterruptListenerStart)?;
    let mut child =
        tokio::process::Command::from(grapt_service::launcher_environment::command(entry))
            .args(arguments)
            .kill_on_drop(true)
            .spawn()
            .map_err(PackageError::io("bundled StateEngine cannot start"))?;
    // Console interrupts reach the child directly in the inherited group.
    // Retain the guard while it handles the interrupt and exits.
    loop {
        tokio::select! {
            status = child.wait() => return status
                .map(|status| status.code().unwrap_or(130))
                .map_err(PackageError::io("bundled StateEngine wait failed"))
                .map_err(InstallationError::Package),
            _ = interrupt.recv() => {}
        }
    }
}

/// The attested StateEngine entry of the installation running `binary`, with
/// the shared guard that keeps prune from retiring it while it runs. `None`
/// when the installation ships no StateEngine or has no release manifest.
pub fn installed_stateengine(
    binary: &Path,
) -> Result<Option<(PathBuf, Option<PrefixGuard>)>, InstallationError> {
    let (root, guard) = selected(binary)?;
    let manifest = std::fs::symlink_metadata(root.join("release-manifest.json"));
    if matches!(&manifest, Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
        return Ok(None);
    }
    match package::bundled_entry(&root) {
        Ok(entry) => Ok(Some((entry, guard))),
        Err(InstallationError::Package(PackageError::StateEngineNotIncluded)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn fixed_prefix(binary: &Path) -> Result<Option<PathBuf>, InstallationError> {
    let name = if cfg!(windows) { "se.exe" } else { "se" };
    if binary.file_name().is_none_or(|actual| {
        if cfg!(windows) {
            !actual.to_string_lossy().eq_ignore_ascii_case(name)
        } else {
            actual != name
        }
    }) {
        return Ok(None);
    }
    let Some(bin) = binary
        .parent()
        .filter(|bin| bin.file_name().is_some_and(|name| name == "bin"))
    else {
        return Ok(None);
    };
    let prefix = bin
        .parent()
        .ok_or(PackageError::MissingBundledLauncherPrefix)?;
    match std::fs::symlink_metadata(prefix.join("se-bootstrap.json")) {
        Ok(_) => {
            io::read(&prefix.join("se-bootstrap.json"), 16 * 1024)?;
            Ok(Some(prefix.to_path_buf()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(PackageError::Io {
            op: "bundled launcher ownership is unreadable",
            source: error,
        }
        .into()),
    }
}

fn selected(binary: &Path) -> Result<(PathBuf, Option<PrefixGuard>), InstallationError> {
    let prefix = match fixed_prefix(binary)? {
        Some(prefix) => Some(prefix),
        None => prefix_of_binary(binary)?,
    };
    let Some(prefix) = prefix else {
        return Ok((
            binary
                .parent()
                .ok_or(PackageError::MissingLauncherDirectory)?
                .to_path_buf(),
            None,
        ));
    };
    #[cfg(windows)]
    let prefix = {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or(InstallationError::MissingLocalAppData)?;
        super::windows_bootstrap::creation_prefix(&prefix, &local)?
    };
    let guard = PrefixGuard::shared(&prefix)?;
    let identity = transition::pointer(&prefix)?.ok_or(PackageError::MissingActiveBuild)?;
    Ok((
        prefix.join("versions").join(identity).join("bin"),
        Some(guard),
    ))
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn selected_root(binary: &Path) -> Result<PathBuf, InstallationError> {
    selected(binary).map(|(root, _guard)| root)
}
