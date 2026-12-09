//! Bounded regular-file I/O for the local installer. Linux only in slice one.

use crate::installation::{error::InstallFileError, InstallationError};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(super) fn regular(path: &Path) -> Result<File, InstallationError> {
    directory(path.parent().ok_or(InstallFileError::MissingInputParent)?)?;
    let before = std::fs::symlink_metadata(path).map_err(InstallFileError::InspectInput)?;
    if !before.is_file() || before.file_type().is_symlink() {
        return Err(InstallFileError::LinkedOrNonregularInput.into());
    }
    directory(path.parent().ok_or(InstallFileError::MissingInputParent)?)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(InstallFileError::OpenInput)?;
    let opened = file.metadata().map_err(InstallFileError::IdentifyInput)?;
    if !opened.is_file() || before.dev() != opened.dev() || before.ino() != opened.ino() {
        return Err(InstallFileError::InputChangedWhileOpened.into());
    }
    Ok(file)
}

pub(super) fn read(path: &Path, cap: u64) -> Result<Vec<u8>, InstallationError> {
    let file = regular(path)?;
    let mut bytes = Vec::new();
    file.take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(InstallFileError::ReadInput)?;
    if bytes.len() as u64 > cap {
        return Err(InstallFileError::InputTooLarge.into());
    }
    Ok(bytes)
}

pub(super) fn directory(path: &Path) -> Result<(), InstallationError> {
    if path.components().count() > 64 {
        return Err(InstallFileError::DirectoryExceedsComponentBound.into());
    }
    let mut current = std::path::PathBuf::new();
    for component in path.components() {
        current.push(component);
        let metadata =
            std::fs::symlink_metadata(&current).map_err(InstallFileError::InspectDirectory)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(InstallFileError::LinkedInstallerDirectory.into());
        }
    }
    // The per-user prefix is trusted against same-user replacement. These
    // immediate checks detect links/corruption; they do not promise openat-style
    // isolation from a process that can already replace the user's binaries.
    if current.as_os_str().is_empty() {
        return Err(InstallFileError::MissingDirectoryPath.into());
    }
    Ok(())
}

pub(super) fn sync_directory(path: &Path) -> Result<(), InstallationError> {
    directory(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(InstallFileError::OpenDirectory)?;
    file.sync_all()
        .map_err(|error| InstallationError::InstallFile(InstallFileError::SyncDirectory(error)))
}

pub(super) fn write_new(path: &Path, bytes: &[u8]) -> Result<(), InstallationError> {
    directory(path.parent().ok_or(InstallFileError::MissingRecordParent)?)?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(InstallFileError::CreateRecord)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| InstallationError::InstallFile(InstallFileError::SyncRecord(error)))
}

pub(super) fn replace(path: &Path, bytes: &[u8]) -> Result<(), InstallationError> {
    let parent = path.parent().ok_or(InstallFileError::MissingRecordParent)?;
    directory(parent)?;
    let name = path
        .file_name()
        .ok_or(InstallFileError::MissingRecordName)?;
    let mut temporary = name.to_os_string();
    temporary.push(".new");
    let temporary = parent.join(temporary);
    // Only the exclusive prefix owner may remove its interrupted temporary.
    match std::fs::symlink_metadata(&temporary) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            std::fs::remove_file(&temporary).map_err(InstallFileError::RemoveTemporary)?;
        }
        Ok(_) => return Err(InstallFileError::UnsafeTemporaryFile.into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(InstallFileError::TemporaryUnreadable(error).into()),
    }
    write_new(&temporary, bytes)?;
    std::fs::rename(&temporary, path).map_err(InstallFileError::ReplaceRecord)?;
    sync_directory(parent)
}
