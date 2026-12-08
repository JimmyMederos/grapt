//! Retained verified file identities, under the trusted per-user prefix model.

use crate::installation::{error::InstallFileError, InstallationError};
use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use super::io;

#[derive(Debug)]
pub(super) struct Stamp {
    // Retention prevents an unlinked inode from being recycled into its name.
    pub(super) file: File,
    metadata: Metadata,
}

impl Stamp {
    /// A rename changes ctime on Linux. Retain the same open inode and require
    /// every other content and permission attribute to survive publication.
    pub(super) fn after_rename(&self, path: &Path) -> Result<Self, InstallationError> {
        let file = self
            .file
            .try_clone()
            .map_err(InstallFileError::PublishedLauncherHandleUnavailable)?;
        let published = Self::capture(file)?;
        let before = &self.metadata;
        let after = &published.metadata;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || before.len() != after.len()
            || before.mtime() != after.mtime()
            || before.mtime_nsec() != after.mtime_nsec()
            || before.mode() != after.mode()
        {
            return Err(InstallFileError::VerifiedLauncherChangedDuringPublication.into());
        }
        published.recheck(path)?;
        Ok(published)
    }

    pub(super) fn capture(file: File) -> Result<Self, InstallationError> {
        let metadata = file
            .metadata()
            .map_err(InstallFileError::VerifiedInputIdentified)?;
        Ok(Self { file, metadata })
    }

    pub(super) fn directory(path: &Path) -> Result<Self, InstallationError> {
        io::directory(path)?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .map_err(InstallFileError::VerifiedDirectoryOpened)?;
        let stamp = Self::capture(file)?;
        stamp.recheck(path)?;
        Ok(stamp)
    }

    pub(super) fn recheck(&self, path: &Path) -> Result<(), InstallationError> {
        let named = if self.metadata.is_dir() {
            io::directory(path)?;
            std::fs::symlink_metadata(path)
                .map_err(InstallFileError::VerifiedDirectoryUnreadable)?
        } else {
            io::regular(path)?
                .metadata()
                .map_err(InstallFileError::VerifiedInputUnreadable)?
        };
        let expected = &self.metadata;
        if expected.dev() != named.dev()
            || expected.ino() != named.ino()
            || expected.is_dir() != named.is_dir()
            || (!expected.is_dir()
                && (expected.len() != named.len()
                    || expected.mtime() != named.mtime()
                    || expected.mtime_nsec() != named.mtime_nsec()
                    || expected.ctime() != named.ctime()
                    || expected.ctime_nsec() != named.ctime_nsec()
                    || expected.mode() != named.mode()))
        {
            return Err(InstallFileError::VerifiedInputChangedBeforeActivation.into());
        }
        Ok(())
    }
}

pub(super) fn read(path: &Path, cap: u64) -> Result<(Vec<u8>, Stamp), InstallationError> {
    let stamp = Stamp::capture(io::regular(path)?)?;
    let mut bytes = Vec::new();
    (&stamp.file)
        .take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(InstallFileError::PackageRecordRead)?;
    if bytes.len() as u64 > cap {
        return Err(InstallFileError::PackageRecordExceedsByteBound.into());
    }
    stamp.recheck(path)?;
    Ok((bytes, stamp))
}
