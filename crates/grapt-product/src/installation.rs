//! Product lifetime exclusion and the store owner's read-only rollback check.

use std::path::{Path, PathBuf};

use grapt_service::installation::{prefix_of_binary, PrefixError, PrefixGuard};
use grapt_store::migration::preflight::{
    preflight_metadata_read_only, Obstruction, StoreReadiness,
};

#[cfg(windows)]
#[path = "installation_windows.rs"]
mod windows;

use crate::product_refusal::{ProductRefusal, STORE_RECOVERY};

#[derive(Debug, thiserror::Error)]
pub(super) enum InstallationGuardError {
    #[error("product binary cannot be located: {0:?}")]
    BinaryLocation(std::io::ErrorKind),
    #[error("{0}")]
    Prefix(#[from] PrefixError),
    #[cfg(any(target_os = "linux", windows))]
    #[error("active installation cannot be selected: {0:?}")]
    ActiveSelection(std::io::ErrorKind),
    #[cfg(any(target_os = "linux", windows))]
    #[error("product has no immutable version")]
    MissingImmutableVersion,
    #[cfg(any(target_os = "linux", windows))]
    #[error("this product is no longer active; restart with {} code", .0.display())]
    InactiveProduct(PathBuf),
    #[cfg(windows)]
    #[error("installation current must be a regular pointer file")]
    PointerNotRegularFile,
    #[cfg(windows)]
    #[error("active installation pointer cannot open: {0:?}")]
    PointerOpen(std::io::ErrorKind),
    #[cfg(windows)]
    #[error("active installation pointer is unreadable: {0:?}")]
    PointerMetadata(std::io::ErrorKind),
    #[cfg(windows)]
    #[error("installation current changed before selection")]
    PointerChanged,
    #[cfg(windows)]
    #[error("active installation pointer cannot be read: {0:?}")]
    PointerRead(std::io::ErrorKind),
    #[cfg(windows)]
    #[error("{0}")]
    InvalidPointer(&'static str),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProfileCheckError {
    #[error("usage: grapt-server check-profile --service <profile>")]
    Usage,
    #[error("profile check requires a real directory")]
    NotRealDirectory,
    #[error("profile cannot be inspected: {0:?}")]
    Inspect(std::io::ErrorKind),
    #[error("profile store is unreadable; repair access before reverting")]
    StoreUnreadable,
    #[error("profile store needs recovery by its current build; start it and quit cleanly before reverting")]
    HotJournal,
    #[error("profile store at {}: {cause:?}. {STORE_RECOVERY}", path.display())]
    QuarantinedOrCorrupt {
        path: PathBuf,
        cause: Box<Obstruction>,
    },
}

pub(super) fn platform_refusal(error: grapt_platform::PlatformRefusal) -> ProductRefusal {
    match error {
        grapt_platform::PlatformRefusal::Config(
            cause @ grapt_platform::ConfigPublicationError::LocalModeRemoved,
        ) => ProductRefusal::TerminalSetup(cause.to_string()),
        grapt_platform::PlatformRefusal::Store(
            cause @ grapt_platform::PlatformStoreRefusal::CorruptOrQuarantined(_),
        ) => ProductRefusal::StoreCompatibility(cause),
        other => ProductRefusal::Platform(other.to_string()),
    }
}

pub(super) fn guard() -> Result<Option<PrefixGuard>, InstallationGuardError> {
    let binary = std::env::current_exe()
        .map_err(|error| InstallationGuardError::BinaryLocation(error.kind()))?;
    let Some(prefix) = prefix_of_binary(&binary)? else {
        return Ok(None);
    };
    let guard = PrefixGuard::shared(&prefix)?;
    #[cfg(target_os = "linux")]
    {
        let target = std::fs::read_link(prefix.join("current"))
            .map_err(|error| InstallationGuardError::ActiveSelection(error.kind()))?;
        let version = binary
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .ok_or(InstallationGuardError::MissingImmutableVersion)?;
        if target != Path::new("versions").join(version) {
            return Err(InstallationGuardError::InactiveProduct(
                prefix.join("current/bin/grapt"),
            ));
        }
    }
    #[cfg(windows)]
    windows::selected(&prefix, &binary)?;
    Ok(Some(guard))
}

// This command is exempt from the prefix shared lock: revert already holds
// it exclusively. It only delegates to the store's read-only preflight and
// never starts election, services, config, providers or a writable database.
pub(super) fn check(arguments: &[String]) -> Result<(), ProfileCheckError> {
    if arguments.len() != 3
        || arguments[1] != "--service"
        || arguments[2].is_empty()
        || arguments[2].len() > 4096
        || arguments[2].chars().any(char::is_control)
    {
        return Err(ProfileCheckError::Usage);
    }
    let profile = Path::new(&arguments[2]);
    match std::fs::symlink_metadata(profile) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err(ProfileCheckError::NotRealDirectory),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(ProfileCheckError::Inspect(error.kind())),
    }
    // This is revert's "can the profile be opened" probe, run as a child under a
    // hard ten-second timeout. It asks the same question a ready open asks, and
    // must answer in milliseconds on any store size: a full page walk here would
    // time out every revert on a large store and refuse it.
    match preflight_metadata_read_only(&profile.join("database.sqlite3")) {
        StoreReadiness::Absent
        | StoreReadiness::Ready
        | StoreReadiness::Slow
        | StoreReadiness::MigrationNeeded(_) => Ok(()),
        StoreReadiness::Unreadable(_) => Err(ProfileCheckError::StoreUnreadable),
        StoreReadiness::HotJournal => Err(ProfileCheckError::HotJournal),
        StoreReadiness::QuarantinedOrCorrupt(cause) => {
            Err(ProfileCheckError::QuarantinedOrCorrupt {
                path: profile.join("database.sqlite3"),
                cause: Box::new(cause),
            })
        }
    }
}
