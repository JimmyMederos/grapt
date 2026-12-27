//! Local package installation; service election and store writes stay elsewhere.

mod error;
#[cfg(target_os = "linux")]
pub use error::ReleaseSignatureError;
pub use error::{
    AclError, ActivationError, CompatibilityAliasError, InstallCommandError, InstallFileError,
    InstallPermissionError, InstallationError, LauncherError, PackageError, PruneError,
    RetentionError, UserPathError,
};

#[cfg(any(target_os = "linux", windows, test))]
mod bounds {
    //! One bounded tree budget for copying, permission checks and retirement.

    // The payload permits 8192 files and at most twice as many total entries.
    // Leave room for the Grapt binaries, receipts and plugin runtime as well.
    pub(super) const TREE_ENTRIES: usize = 16_640;
    #[cfg(any(target_os = "linux", windows))]
    pub(super) const TREE_DEPTH: usize = 20;
    #[cfg(any(target_os = "linux", windows))]
    pub(super) const VERSION_ENTRIES: usize = TREE_ENTRIES * 64;
}

#[cfg(any(target_os = "linux", windows))]
mod bundled;
#[cfg(any(target_os = "linux", windows))]
mod commands;
#[cfg(any(target_os = "linux", windows))]
mod fingerprint;
#[cfg(any(target_os = "linux", windows))]
mod inventory;
#[cfg(target_os = "linux")]
mod io;
#[cfg(any(target_os = "linux", windows))]
pub(crate) mod launchers;
#[cfg(any(target_os = "linux", windows))]
mod package;
#[cfg(any(target_os = "linux", windows))]
mod publisher_policy;
#[cfg(any(target_os = "linux", windows))]
mod pre_rename {
    //! The installation from before the product rename: where it sits, and which
    //! HOME-global command aliases it still owns. Upgrades across the rename install
    //! a fresh prefix and never touch the old one, so both answers live here once.

    /// The installation directory name from before the product rename.
    pub(super) const PREFIX_NAME: &str = "secode"; // grapt-rename: keep

    /// The pre-rename installation beside a `grapt` prefix, if one sits there. Only
    /// a `grapt` prefix has a legacy sibling; that is true on every platform.
    pub(super) fn sibling(prefix: &std::path::Path) -> Option<std::path::PathBuf> {
        if prefix.file_name()? != "grapt" {
            return None;
        }
        Some(prefix.parent()?.join(PREFIX_NAME))
    }

    /// Whether the HOME-global alias at `path` belongs to the pre-rename
    /// installation: its record claims `se` and the link still points at its own
    /// binary. `~/.local/bin/se` is global, so another prefix cannot resolve the
    /// collision, and publishing over it would take over the old command.
    #[cfg(target_os = "linux")]
    pub(super) fn owns_se(
        path: &std::path::Path,
        legacy: &std::path::Path,
        owned: &[String],
    ) -> bool {
        owned.iter().any(|name| name == "se")
            && std::fs::read_link(path).is_ok_and(|target| target == legacy.join("bin/se"))
    }
}
#[cfg(any(target_os = "linux", windows))]
mod progress;
#[cfg(any(target_os = "linux", windows))]
mod prune_manifest;
#[cfg(target_os = "linux")]
mod release_signature;
#[cfg(target_os = "linux")]
mod snapshot;
#[cfg(any(target_os = "linux", windows))]
mod stage;
#[cfg(any(target_os = "linux", windows))]
mod start;
#[cfg(any(target_os = "linux", windows))]
mod transition;
#[cfg(any(windows, all(test, target_os = "linux")))]
mod user_path;

#[cfg(not(windows))]
pub const HELP: &str = "usage: grapt update --from <package-directory> [--prefix <installation>] [--release-key <public-key> | --allow-unsigned]\n       grapt update --prune [--prefix <installation>]\n       grapt revert [--prefix <installation>] [--profile <profile>]\n       grapt uninstall [--prefix <installation>]\n\nInstall a verified local Linux package or return to the previous build.\nQuit grapt code and stop services from this installation first.\nPrune explicitly retires old inactive packages, keeping current and three others including the revert target.\nUninstall removes owned command exposure, retaining installed versions and profiles.\nNo download, signing service or profile migration occurs.\nRun update from the installed grapt: it checks the package's release-manifest.sig against its embedded release key before staging anything. A build without one needs --release-key <64 hex digits>, or --allow-unsigned for a local build you trust.\nThe default installation is $XDG_DATA_HOME/grapt or ~/.local/share/grapt.";

#[cfg(windows)]
pub const HELP: &str = "usage: grapt update --from <package-directory> [--prefix <installation>] [--publisher <subject> | --allow-unsigned] [--refresh-launcher] [--no-path]\n       grapt update --prune [--prefix <installation>]\n       grapt revert [--prefix <installation>] [--profile <profile>] [--publisher <subject> | --allow-unsigned] [--no-path]\n       grapt uninstall [--prefix <installation>] [--no-path]\n\nInstall a verified local Windows package or return to the previous build.\nQuit grapt code and stop services from this installation first.\nPrune explicitly retires old inactive packages, keeping current and three others including the revert target.\nUninstall removes owned command exposure, retaining installed versions and profiles.\nNo download, signing service or profile migration occurs.\nSigned Windows packages require an expected Authenticode signer via --publisher <subject>, a publisher-pinned build, or an already-signed installation; unsigned local packages require explicit --allow-unsigned.\nUse --refresh-launcher from an extracted package after quitting installed apps to update the fixed launcher.\nUse --no-path for a portable install that leaves USER Path unchanged; pass it again on update --from, revert and uninstall (not update --prune).\nThe default installation is %LOCALAPPDATA%\\grapt; custom prefixes must stay inside LOCALAPPDATA.";

/// A path as an installer message shows it. On Windows the resolved prefix
/// is verbatim (`\\?\C:\...`); the user sees the ordinary spelling unless
/// Windows needs the verbatim one to reach that path.
#[cfg(any(target_os = "linux", windows, test))]
fn display_path(path: &std::path::Path) -> String {
    #[cfg(windows)]
    {
        windows_bootstrap::display_path(path)
    }
    #[cfg(not(windows))]
    {
        path.display().to_string()
    }
}

#[cfg(windows)]
pub async fn windows_redirect(
    arguments: &[std::ffi::OsString],
) -> Result<Option<i32>, InstallationError> {
    match windows_launcher()? {
        Some(launcher) => launcher.redirect(arguments).await,
        None => Ok(None),
    }
}

#[cfg(windows)]
pub(crate) struct WindowsLauncher {
    binary: std::path::PathBuf,
    local: std::path::PathBuf,
}

#[cfg(windows)]
impl WindowsLauncher {
    pub(crate) async fn redirect(
        &self,
        arguments: &[std::ffi::OsString],
    ) -> Result<Option<i32>, InstallationError> {
        windows_bootstrap::redirect(&self.binary, &self.local, arguments).await
    }
}

#[cfg(windows)]
pub(crate) fn windows_launcher() -> Result<Option<WindowsLauncher>, InstallationError> {
    let binary = std::env::current_exe().map_err(InstallationError::LocateInstallationBinary)?;
    if windows_bootstrap::installed_prefix(&binary)?.is_none() {
        return Ok(None);
    }
    let local = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .ok_or(InstallCommandError::LocalAppDataUnknownEntry)?;
    Ok(Some(WindowsLauncher { binary, local }))
}

/// The binary a server verb is started from. For the fixed Windows launcher
/// that is the active build, so the started process is the server whose
/// readiness its parent waits on, not a launcher forwarding to it; that
/// selection holds until this value is dropped, after the spawn.
#[derive(Debug)]
pub(crate) struct ServerLaunch {
    binary: std::path::PathBuf,
    #[cfg(windows)]
    _active: Option<windows_bootstrap::ActiveServer>,
}

impl ServerLaunch {
    pub(crate) fn binary(&self) -> &std::path::Path {
        &self.binary
    }
}

pub(crate) fn server_launch(product: &std::path::Path) -> Result<ServerLaunch, InstallationError> {
    #[cfg(windows)]
    if windows_bootstrap::installed_prefix(product)?.is_some() {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .ok_or(InstallCommandError::LocalAppDataUnknownEntry)?;
        if let Some(active) = windows_bootstrap::active_server(product, &local)? {
            return Ok(ServerLaunch {
                binary: active.binary().to_path_buf(),
                _active: Some(active),
            });
        }
    }
    Ok(ServerLaunch {
        binary: product.to_path_buf(),
        #[cfg(windows)]
        _active: None,
    })
}

type InstallExecution = crate::execution::Execution<'static, Result<String, InstallationError>>;

pub async fn run(arguments: &[String]) -> Result<String, InstallationError> {
    dispatch(arguments).resolve().await
}

pub(crate) fn dispatch(arguments: &[String]) -> InstallExecution {
    if arguments
        .first()
        .is_some_and(|value| value == "recover-sign-in")
    {
        return recovery::run(&arguments[1..]);
    }
    if arguments
        .get(1)
        .is_some_and(|argument| argument == "--help" || argument == "-h")
    {
        return InstallExecution::Ready(Ok(HELP.into()));
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        commands::dispatch(arguments)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        InstallExecution::Ready(Err(InstallCommandError::LocalUpdateRevertUnsupported.into()))
    }
}

mod recovery;

/// Called before dispatch, covering active-version selection through child startup.
/// The product also takes its own guard, independent of its CLI parent's life.
#[cfg(any(target_os = "linux", windows))]
pub use start::prepare;

/// Create the missing directories of an installation prefix, one owned
/// component at a time; an existing link or non-directory refuses.
#[cfg(any(target_os = "linux", windows))]
fn prefix_directory(path: &std::path::Path) -> Result<(), InstallationError> {
    #[cfg(unix)]
    use std::os::unix::fs::DirBuilderExt;
    #[cfg(windows)]
    io::direct_path(path)?;
    // Create only missing ancestors. Inspect each component before any lock or
    // installation effect; a symlink is not treated as a directory.
    let mut current = std::path::PathBuf::new();
    for part in path.components() {
        current.push(part);
        #[cfg(windows)]
        if matches!(part, std::path::Component::Prefix(_)) {
            continue;
        }
        match std::fs::symlink_metadata(&current) {
            Ok(_) => io::directory(&current)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(unix)]
                let mut builder = std::fs::DirBuilder::new();
                #[cfg(not(unix))]
                let builder = std::fs::DirBuilder::new();
                #[cfg(unix)]
                builder.mode(0o700);
                builder
                    .create(&current)
                    .map_err(InstallCommandError::CreateDirectory)?;
                if let Some(parent) = current.parent() {
                    io::sync_directory(parent)?;
                }
            }
            Err(error) => return Err(InstallCommandError::DirectoryUnreadable(error).into()),
        }
    }
    Ok(())
}

/// Shared durable namespace publication for per-user records.
pub(crate) fn sync_directory(path: &std::path::Path) -> Result<(), InstallationError> {
    #[cfg(any(target_os = "linux", windows))]
    {
        io::sync_directory(path)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| {
                InstallationError::InstallCommand(InstallCommandError::DirectoryPublication(error))
            })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(InstallCommandError::DurableDirectoryPublicationUnsupported.into())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(any(target_os = "linux", windows))]
mod prune;
#[cfg(any(target_os = "linux", windows))]
mod prune_policy;
#[cfg(any(target_os = "linux", windows))]
mod prune_tree;
#[cfg(any(windows, all(test, target_os = "linux")))]
mod windows_pointer;

#[cfg(any(windows, test))]
mod acl;
#[cfg(any(windows, test))]
mod acl_batch;
#[cfg(any(windows, test))]
mod acl_objects;
#[cfg(windows)]
mod windows_acl;
#[cfg(windows)]
mod windows_io;

#[cfg(windows)]
mod windows_bootstrap;

#[cfg(windows)]
mod windows_reader;
#[cfg(windows)]
mod windows_signing;
#[cfg(windows)]
mod windows_snapshot;

#[cfg(windows)]
use windows_io as io;
#[cfg(windows)]
use windows_snapshot as snapshot;
#[cfg(all(test, windows))]
mod windows_stage_tests;

#[cfg(any(target_os = "linux", windows))]
pub use bundled::installed_stateengine;
#[cfg(any(target_os = "linux", windows))]
pub use bundled::run as bundled_stateengine;
#[cfg(windows)]
pub use user_path::worker as user_path_worker;
