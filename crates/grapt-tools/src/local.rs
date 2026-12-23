//! Local file reads, search, text patches and terminal I/O support, over the
//! bounded byte capture and unlinked filesystem access they all share.
//!
//! The application owns authorization, process adapters and durable effects.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

/// Maximum bytes in one local file effect.
pub const FILE_EFFECT_MAX_BYTES: u64 = 1_024 * 1_024;

pub mod patch;
pub mod read_lines;
pub mod read_window;
#[cfg(feature = "codemode")]
pub mod schema;
pub mod search;
pub mod terminal;

#[derive(Debug, thiserror::Error)]
pub enum BoundedReadError {
    #[error("unreadable: {0}")]
    Unreadable(#[source] io::Error),
    #[error("file byte bound exceeded")]
    ByteBound,
}

pub(crate) fn capture(reader: impl Read, limit: u64) -> Result<Vec<u8>, BoundedReadError> {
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

pub fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, BoundedReadError> {
    let reader =
        open_regular(path, OpenOptions::new().read(true)).map_err(BoundedReadError::Unreadable)?;
    capture(reader, limit)
}

/// [`open_below`], captured up to `limit`.
pub fn read_below(root: &Path, path: &Path, limit: u64) -> Result<Vec<u8>, BoundedReadError> {
    capture(
        open_below(root, path).map_err(BoundedReadError::Unreadable)?,
        limit,
    )
}

/// Open an authorized file for reading. Below `root`, where a command could
/// swap a directory for a link after authorization, every component is opened
/// from its parent's handle and a link anywhere refuses.
pub fn open_below(root: &Path, path: &Path) -> io::Result<File> {
    match path.strip_prefix(root) {
        Ok(relative) => WorkspaceRead::open(&std::fs::canonicalize(root)?)?.file(relative),
        Err(_) => open_regular(path, OpenOptions::new().read(true)),
    }
}

/// A FIFO can be substituted between checking a path and opening it. Open
/// without blocking, then inspect the handle that would actually be used.
pub fn open_regular(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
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
pub fn reject_links(root: &Path, relative: &Path) -> Result<(), PathWalkError> {
    walk_without_links(root, relative, || {
        format!("{} not found", relative.display())
    })
}

#[derive(Debug, thiserror::Error)]
pub enum PathWalkError {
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
pub fn walk_without_links(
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

/// An open workspace is the read authority. Each step opens a single normal
/// component relative to a directory handle and refuses links and reparse points.
#[derive(Debug)]
pub struct WorkspaceRead(File);

impl WorkspaceRead {
    pub fn open(root: &Path) -> io::Result<Self> {
        let directory = workspace_directory(root)?;
        check_kind(&directory, true)?;
        Ok(Self(directory))
    }

    pub fn still_at(&self, root: &Path) -> io::Result<bool> {
        Ok(same_file::Handle::from_file(self.0.try_clone()?)?
            == same_file::Handle::from_file(workspace_directory(root)?)?)
    }

    pub fn read(&self, relative: &Path, limit: u64) -> Result<Vec<u8>, BoundedReadError> {
        capture(
            self.file(relative).map_err(BoundedReadError::Unreadable)?,
            limit,
        )
    }

    fn file(&self, relative: &Path) -> io::Result<File> {
        use std::path::Component;
        let mut components = relative.components().peekable();
        let mut directory = self.0.try_clone()?;
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected a workspace-relative path",
                ));
            };
            let is_directory = components.peek().is_some();
            let child = workspace_child(&directory, Path::new(name), is_directory)?;
            check_kind(&child, is_directory)?;
            if !is_directory {
                return Ok(child);
            }
            directory = child;
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a workspace file",
        ))
    }
}

fn check_kind(file: &File, directory: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    if is_link(&metadata)
        || if directory {
            !metadata.is_dir()
        } else {
            !metadata.is_file()
        }
    {
        return Err(io::Error::other(
            "requires a link-free workspace directory or regular file",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn workspace_directory(path: &Path) -> io::Result<File> {
    use nix::fcntl::{open, OFlag};
    use nix::sys::stat::Mode;
    Ok(File::from(open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?))
}

#[cfg(unix)]
fn workspace_child(parent: &File, name: &Path, directory: bool) -> io::Result<File> {
    use nix::fcntl::{openat, OFlag};
    use nix::sys::stat::Mode;
    let required = if directory {
        OFlag::O_DIRECTORY
    } else {
        OFlag::O_NONBLOCK
    };
    Ok(File::from(openat(
        parent,
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | required,
        Mode::empty(),
    )?))
}

#[cfg(windows)]
fn workspace_directory(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
        .open(path)
}

#[cfg(windows)]
fn workspace_child(parent: &File, name: &Path, directory: bool) -> io::Result<File> {
    let mut options = fs_at::OpenOptions::default();
    options.read(true).follow(false);
    if directory {
        options.open_dir_at(parent, name)
    } else {
        options.open_at(parent, name)
    }
}

#[cfg(not(any(unix, windows)))]
fn workspace_directory(_path: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "workspace handle traversal is unavailable",
    ))
}

#[cfg(not(any(unix, windows)))]
fn workspace_child(_parent: &File, _name: &Path, _directory: bool) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "workspace handle traversal is unavailable",
    ))
}

#[cfg(all(unix, test))]
mod workspace_tests {
    use super::*;

    #[test]
    fn anchored_workspace_refuses_an_ancestor_replaced_by_a_symlink() -> io::Result<()> {
        let workspace = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let original = workspace.path().join("src");
        std::fs::create_dir(&original)?;
        std::fs::write(original.join("test.rs"), b"workspace")?;
        std::fs::write(outside.path().join("test.rs"), b"external")?;
        let authority = WorkspaceRead::open(workspace.path())?;
        let requested = Path::new("src/test.rs");
        let read = authority.read(requested, 64).map_err(io::Error::other)?;
        assert_eq!(read, b"workspace");
        std::fs::rename(&original, workspace.path().join("moved"))?;
        std::os::unix::fs::symlink(outside.path(), original)?;
        assert!(matches!(
            authority.read(requested, 64),
            Err(BoundedReadError::Unreadable(_))
        ));
        Ok(())
    }
}
