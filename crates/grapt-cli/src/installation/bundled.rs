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
    run_entry(&entry, arguments).await
}

/// Dispatch the attested bundled StateEngine entry with the caller's own
/// environment intact. A process inside an agent seat keeps its `STATEENGINE_*`
/// identity so StateEngine enforces that seat's authority instead of
/// relabelling the invocation as the owner.
async fn run_entry(entry: &Path, arguments: &[OsString]) -> Result<i32, InstallationError> {
    // Keep the selected physical entry leased until its process exits. The
    // selected guard prevents prune from retiring the runtime while it runs.
    let _entry = io::regular(entry)?;
    #[cfg(target_os = "linux")]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(InstallationError::InterruptListenerStart)?;
    #[cfg(windows)]
    let mut interrupt =
        tokio::signal::windows::ctrl_c().map_err(InstallationError::InterruptListenerStart)?;
    let mut child = tokio::process::Command::new(entry)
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
        Ok(entry) => {
            // Check the physical entry and its ancestors as for direct dispatch.
            io::regular(&entry)?;
            Ok(Some((entry, guard)))
        }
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const SEAT_PROBE_DIR: &str = "GRAPT_TEST_BUNDLED_SEAT_PROBE";
    const FIXTURE_AGENT: &str = "agent-seat-42";
    const FIXTURE_PROJECT: &str = "project-seat-7";

    #[tokio::test(flavor = "multi_thread")]
    async fn bundled_seat_probe_child() -> Result<(), Box<dyn std::error::Error>> {
        let Some(directory) = std::env::var_os(SEAT_PROBE_DIR).map(PathBuf::from) else {
            return Ok(());
        };
        let entry = directory.join("se");
        std::fs::write(
            &entry,
            "#!/bin/sh\nprintf '%s:%s\n' \"${STATEENGINE_AGENT_ID:-owner}\" \"${STATEENGINE_PROJECT_ID:-absent}\" > \"$(dirname \"$0\")/observed\"\n",
        )?;
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o700))?;
        let code = run_entry(&entry, &[OsString::from("msg"), OsString::from("send")]).await?;
        assert_eq!(code, 0);
        Ok(())
    }

    #[test]
    fn bundled_launcher_preserves_stateengine_seat_identity(
    ) -> Result<(), Box<dyn std::error::Error>> {
        static NEXT_DIR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = loop {
            let seq = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = std::env::temp_dir()
                .join(format!("grapt-bundled-seat-{}-{seq}", std::process::id()));
            match std::fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "installation::bundled::tests::bundled_seat_probe_child",
                    "--nocapture",
                ])
                .env(SEAT_PROBE_DIR, dir.as_os_str())
                .env("STATEENGINE_AGENT_ID", FIXTURE_AGENT)
                .env("STATEENGINE_PROJECT_ID", FIXTURE_PROJECT)
                .output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let observed = std::fs::read_to_string(dir.join("observed"))?;
            assert_eq!(
                observed.trim(),
                format!("{FIXTURE_AGENT}:{FIXTURE_PROJECT}"),
                "bundled launcher stripped STATEENGINE_* seat identity and escalated to owner"
            );
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&dir);
        result
    }
}
