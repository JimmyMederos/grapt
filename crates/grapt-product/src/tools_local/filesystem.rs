//! Bounded byte capture and unlinked filesystem access shared by local tools.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

#[cfg(test)]
pub(crate) fn capture(reader: impl Read, limit: u64) -> Result<Vec<u8>, String> {
    capture_typed(reader, limit).map_err(|error| error.to_string())
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BoundedReadError {
    #[error("unreadable: {0}")]
    Unreadable(#[source] io::Error),
    #[error("file byte bound exceeded")]
    ByteBound,
}

fn capture_typed(reader: impl Read, limit: u64) -> Result<Vec<u8>, BoundedReadError> {
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Unreadable)?;
    if bytes.len() as u64 > limit {
        return Err(BoundedReadError::ByteBound);
    }
    Ok(bytes)
}

pub fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    read_bounded_typed(path, limit).map_err(|error| error.to_string())
}

pub(crate) fn read_bounded_typed(path: &Path, limit: u64) -> Result<Vec<u8>, BoundedReadError> {
    let reader =
        open_regular(path, OpenOptions::new().read(true)).map_err(BoundedReadError::Unreadable)?;
    capture_typed(reader, limit)
}

/// A FIFO can be substituted between checking a path and opening it. Open
/// without blocking, then inspect the handle that would actually be used.
pub(crate) fn open_regular(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(io::Error::other("requires a regular file without links"));
    }
    Ok(file)
}

/// Check components relative to an application-validated, authorized workspace root.
pub fn reject_links(root: &Path, relative: &Path) -> Result<(), String> {
    reject_links_typed(root, relative).map_err(|error| error.to_string())
}

pub(crate) fn reject_links_typed(root: &Path, relative: &Path) -> Result<(), PathWalkError> {
    walk_without_links_typed(root, relative, || {
        format!("{} not found", relative.display())
    })
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PathWalkError {
    #[error("{message}")]
    Missing {
        message: String,
        #[source]
        source: io::Error,
    },
    #[error("{} is unreadable: {source}", .path.display())]
    Unreadable {
        path: std::path::PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("coding path contains a symlink or reparse point: {}", .0.display())]
    Linked(std::path::PathBuf),
}

/// Refuses links along an application-validated relative path. Only a NotFound
/// component gets `missing`'s wording; other failures keep their real cause.
pub(crate) fn walk_without_links_typed(
    root: &Path,
    relative: &Path,
    missing: impl Fn() -> String,
) -> Result<(), PathWalkError> {
    let mut current = root.to_path_buf();
    for part in relative.components() {
        current.push(part);
        let metadata = std::fs::symlink_metadata(&current).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                PathWalkError::Missing {
                    message: missing(),
                    source,
                }
            } else {
                PathWalkError::Unreadable {
                    path: relative.into(),
                    source,
                }
            }
        })?;
        if is_link(&metadata) {
            return Err(PathWalkError::Linked(relative.into()));
        }
    }
    Ok(())
}

pub fn is_link(metadata: &std::fs::Metadata) -> bool {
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
