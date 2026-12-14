//! Bounded source reads and scans. Reports never include contents.
use crate::migration::MigrationError;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const FILE_BYTES: usize = 1024 * 1024;
pub(super) const ENTRIES: usize = 2048;

pub(super) fn exists(path: &Path) -> Result<bool, MigrationError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(MigrationError::Inspect {
            path: super::display(path),
            source,
        }),
    }
}

pub(super) fn read(path: &Path) -> Result<Option<Vec<u8>>, MigrationError> {
    if !exists(path)? {
        return Ok(None);
    }
    let parent = super::destination::Parent::open(path, false).map_err(|source| {
        MigrationError::UnstableSourceParent {
            path: super::display(path),
            source,
        }
    })?;
    let file = parent
        .read_file()
        .map_err(|source| MigrationError::AcquireRegularSource {
            path: super::display(path),
            source,
        })?;
    let metadata = file
        .metadata()
        .map_err(MigrationError::io("cannot inspect opened import source"))?;
    if !metadata.is_file() || linked(&metadata) {
        return Err(MigrationError::NonregularSource(super::display(path)));
    }
    let mut bytes = Vec::new();
    file.take(FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| MigrationError::Read {
            path: super::display(path),
            source,
        })?;
    if bytes.len() > FILE_BYTES {
        return Err(MigrationError::SourceTooLarge(super::display(path)));
    }
    Ok(Some(bytes))
}

fn linked(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

pub(super) fn scan(root: &Path) -> Result<Vec<PathBuf>, MigrationError> {
    if !exists(root)? {
        return Ok(Vec::new());
    }
    let mut pending = vec![(root.to_path_buf(), 0)];
    let mut files = Vec::new();
    let mut entries = 0;
    while let Some((path, depth)) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)
            .map_err(MigrationError::io("import source metadata is unreadable"))?;
        if linked(&metadata) {
            return Err(MigrationError::LinkedSourceRefused(super::display(&path)));
        }
        if metadata.is_file() {
            files.push(path);
            continue;
        }
        if !metadata.is_dir() || depth > 16 {
            return Err(MigrationError::Import(
                "source is not a bounded regular tree",
            ));
        }
        for entry in fs::read_dir(path)
            .map_err(MigrationError::io("import source directory is unreadable"))?
        {
            entries += 1;
            if entries > ENTRIES {
                return Err(MigrationError::Import("scan exceeds 2048 entries"));
            }
            pending.push((
                entry
                    .map_err(MigrationError::io("import directory entry is unreadable"))?
                    .path(),
                depth + 1,
            ));
        }
    }
    files.sort();
    Ok(files)
}
