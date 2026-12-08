//! Windows verified snapshots, under the ruled trusted per-user prefix model.

use crate::installation::{error::InstallFileError, InstallationError};
use std::fs::{File, Metadata};
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::path::Path;

use super::windows_io as io;

#[derive(Debug)]
pub(super) struct Stamp {
    // Retain final-name physical identity with no data access. Windows still
    // refuses moving its ancestor while this metadata handle is held.
    identity: same_file::Handle,
    metadata: Metadata,
}

impl Stamp {
    pub(super) fn capture(path: &Path, file: &File) -> Result<Self, InstallationError> {
        let metadata = file
            .metadata()
            .map_err(InstallFileError::VerifiedInputIdentified)?;
        let retained = io::snapshot_identity(path, metadata.is_dir())?;
        let identity = same_file::Handle::from_file(retained)
            .map_err(InstallFileError::VerifiedInputIdentityUnavailable)?;
        let actual = same_file::Handle::from_file(
            file.try_clone()
                .map_err(InstallFileError::VerifiedInputHandleUnavailable)?,
        )
        .map_err(InstallFileError::VerifiedInputIdentityUnavailable)?;
        if identity != actual {
            return Err(InstallFileError::VerifiedInputChangedWhileRetaining.into());
        }
        Ok(Self { identity, metadata })
    }

    pub(super) fn directory(path: &Path) -> Result<Self, InstallationError> {
        let file = io::snapshot_identity(path, true)?;
        let stamp = Self::capture(path, &file)?;
        stamp.recheck(path)?;
        Ok(stamp)
    }

    pub(super) fn recheck(&self, path: &Path) -> Result<(), InstallationError> {
        let file = io::snapshot_identity(path, self.metadata.is_dir())?;
        let named = file
            .metadata()
            .map_err(InstallFileError::VerifiedInputRechecked)?;
        let actual = same_file::Handle::from_file(file)
            .map_err(InstallFileError::VerifiedInputIdentityRechecked)?;
        let expected = &self.metadata;
        if self.identity != actual
            || expected.is_dir() != named.is_dir()
            || (!expected.is_dir()
                && (expected.len() != named.len()
                    || expected.last_write_time() != named.last_write_time()
                    || expected.creation_time() != named.creation_time()
                    || expected.file_attributes() != named.file_attributes()))
        {
            return Err(InstallFileError::VerifiedInputChangedBeforeActivation.into());
        }
        Ok(())
    }
}

pub(super) fn read(path: &Path, cap: u64) -> Result<(Vec<u8>, Stamp), InstallationError> {
    let file = io::snapshot_regular(path)?;
    let stamp = Stamp::capture(path, &file)?;
    let mut bytes = Vec::new();
    (&file)
        .take(
            cap.checked_add(1)
                .ok_or(InstallFileError::PackageRecordBoundOverflows)?,
        )
        .read_to_end(&mut bytes)
        .map_err(InstallFileError::PackageRecordRead)?;
    if bytes.len() as u64 > cap {
        return Err(InstallFileError::PackageRecordExceedsByteBound.into());
    }
    stamp.recheck(path)?;
    Ok((bytes, stamp))
}

#[cfg(test)]
#[path = "windows_snapshot_tests.rs"]
mod tests;
