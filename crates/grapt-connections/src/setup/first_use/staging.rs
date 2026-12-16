//! Bounded private-directory creation and flat staging cleanup primitives.

use crate::store::CONNECTION_CAP;
use std::fs::{self, Metadata};
use std::io;
use std::path::Path;

// Keep the initializer allowance plus state, owner, lock and listing per account.
pub const STAGED_FILE_CAP: usize = 32 + 4 * CONNECTION_CAP;

#[derive(Debug, thiserror::Error)]
pub enum StagingFsError {
    #[error("initialization directory is unreadable")]
    DirectoryUnreadable(#[source] io::Error),
    #[error("initialization directory must be a real private directory")]
    NotPrivateDirectory,
    #[error("initialization directory cannot be created: {:?}", .0.kind())]
    CreateDirectory(#[source] io::Error),
    #[error("profile directory protection failed: {}", grapt_login::profile_security::failure_diagnostic(.0))]
    ProtectDirectory(#[source] io::Error),
    #[error("{protection}. Could not remove the empty staging directory ({:?})", .cleanup.kind())]
    ProtectCleanup {
        #[source]
        protection: Box<StagingFsError>,
        cleanup: io::Error,
    },
    #[error("unfinished initialization must be a real staging directory; preserve it")]
    UnsafeStagingDirectory,
    #[error("unfinished initialization is unreadable: {:?}", .0.kind())]
    StagingUnreadable(#[source] io::Error),
    #[error("unfinished initialization cannot be listed")]
    List(#[source] io::Error),
    #[error("unfinished initialization entry is unreadable")]
    Entry(#[source] io::Error),
    #[error("unfinished initialization file is unreadable")]
    File(#[source] io::Error),
    #[error("unfinished initialization exceeds its flat {STAGED_FILE_CAP}-file bound or contains an unsupported entry; preserve it")]
    UnsafeStagedContents,
    #[error("unfinished initialization file cannot be removed; preserve it")]
    RemoveFile(#[source] io::Error),
    #[error("unfinished initialization directory cannot be removed")]
    RemoveDirectory(#[source] io::Error),
}

pub fn linked(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x0000_0400 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

pub fn private_directory(path: &Path, existing: bool) -> Result<(), StagingFsError> {
    #[cfg(unix)]
    let mut directory = fs::DirBuilder::new();
    #[cfg(not(unix))]
    let directory = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut directory, 0o700);
    match directory.create(path) {
        Ok(()) => protect(path).map_err(|error| match fs::remove_dir(path) {
            Ok(()) => error,
            Err(cleanup) => StagingFsError::ProtectCleanup {
                protection: Box::new(error),
                cleanup,
            },
        }),
        Err(error) if existing && error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata =
                fs::symlink_metadata(path).map_err(StagingFsError::DirectoryUnreadable)?;
            if !metadata.is_dir() || linked(&metadata) {
                return Err(StagingFsError::NotPrivateDirectory);
            }
            protect(path)
        }
        Err(error) => Err(StagingFsError::CreateDirectory(error)),
    }
}

fn protect(path: &Path) -> Result<(), StagingFsError> {
    grapt_login::profile_security::protect_directory(path).map_err(StagingFsError::ProtectDirectory)
}

/// Only the exact reserved generation while its kernel exclusion is held.
/// Validate the complete bounded set before removing anything. No recursive
/// traversal, source-directory cleanup or existing-profile deletion occurs.
pub fn clean_claimed(root: &Path) -> Result<(), StagingFsError> {
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Ok(metadata) if metadata.is_dir() && !linked(&metadata) => {}
        Ok(_) => return Err(StagingFsError::UnsafeStagingDirectory),
        Err(error) => return Err(StagingFsError::StagingUnreadable(error)),
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(root)
        .map_err(StagingFsError::List)?
        .take(STAGED_FILE_CAP + 1)
    {
        let entry = entry.map_err(StagingFsError::Entry)?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(StagingFsError::File)?;
        if files.len() == STAGED_FILE_CAP || !metadata.is_file() || linked(&metadata) {
            return Err(StagingFsError::UnsafeStagedContents);
        }
        files.push(path);
    }
    for path in files {
        fs::remove_file(path).map_err(StagingFsError::RemoveFile)?;
    }
    fs::remove_dir(root).map_err(StagingFsError::RemoveDirectory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Result<Self, String> {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "grapt-connections-staging-{label}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&root).map_err(|error| error.to_string())?;
            Ok(Self(root))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ir_cleanup_is_flat_bounded_and_validates_before_deleting() -> Result<(), String> {
        let scratch = Scratch::new("cleanup-bound")?;
        let root = scratch.0.join("claimed");
        fs::create_dir(&root).map_err(|error| error.to_string())?;
        let over_cap = 32 + 4 * CONNECTION_CAP + 1;
        for index in 0..over_cap {
            fs::write(root.join(format!("file-{index}")), b"IR_KEEP")
                .map_err(|error| error.to_string())?;
        }
        assert!(clean_claimed(&root).is_err());
        for index in 0..over_cap {
            assert_eq!(
                fs::read(root.join(format!("file-{index}"))).map_err(|error| error.to_string())?,
                b"IR_KEEP"
            );
        }
        Ok(())
    }

    #[test]
    fn ir_nonregular_claimed_entry_preserves_siblings() -> Result<(), String> {
        let scratch = Scratch::new("cleanup-directory")?;
        let root = scratch.0.join("claimed");
        fs::create_dir(&root).map_err(|error| error.to_string())?;
        fs::create_dir(root.join("nested")).map_err(|error| error.to_string())?;
        fs::write(root.join("keep"), b"IR_KEEP").map_err(|error| error.to_string())?;
        assert!(clean_claimed(&root).is_err());
        assert!(root.join("nested").is_dir());
        assert_eq!(
            fs::read(root.join("keep")).map_err(|error| error.to_string())?,
            b"IR_KEEP"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ir_linked_staging_and_entries_never_delete_their_targets() -> Result<(), String> {
        let scratch = Scratch::new("cleanup-link")?;
        let foreign = scratch.0.join("foreign");
        fs::create_dir(&foreign).map_err(|error| error.to_string())?;
        fs::write(foreign.join("keep"), b"IR_FOREIGN").map_err(|error| error.to_string())?;
        let stage = scratch.0.join("claimed");
        std::os::unix::fs::symlink(&foreign, &stage).map_err(|error| error.to_string())?;
        assert!(clean_claimed(&stage).is_err());
        fs::remove_file(&stage).map_err(|error| error.to_string())?;
        fs::create_dir(&stage).map_err(|error| error.to_string())?;
        std::os::unix::fs::symlink(foreign.join("keep"), stage.join("linked"))
            .map_err(|error| error.to_string())?;
        assert!(clean_claimed(&stage).is_err());
        assert_eq!(
            fs::read(foreign.join("keep")).map_err(|error| error.to_string())?,
            b"IR_FOREIGN"
        );
        Ok(())
    }
}
