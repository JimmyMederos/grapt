//! Data-only metadata for Git commands that run without repository configuration.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{bounded_read, Directory};
use crate::WorktreeError;

const MAX_INDEX_BYTES: usize = 64 * 1024 * 1024;
const MAX_ALL_INDEX_BYTES: usize = 2 * MAX_INDEX_BYTES;
const MAX_METADATA_BYTES: usize = 1024 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 4096;
const MAX_SHARED_INDEXES: usize = 64;

pub(crate) fn read_inspection_data(
    git_dir: &Path,
    common_dir: &Path,
) -> Result<Vec<(PathBuf, Vec<u8>)>, WorktreeError> {
    let git = Directory::root(git_dir)?;
    let common = Directory::root(common_dir)?;
    let mut data = Vec::new();
    if let Some(index) = git.optional_data("index", MAX_INDEX_BYTES)? {
        let mut remaining = MAX_ALL_INDEX_BYTES - index.len();
        data.push((PathBuf::from("index"), index));
        for name in git.shared_index_names()? {
            let path = PathBuf::from(name);
            let bytes = bounded_read(
                git.read_file(path.as_os_str())?,
                &path,
                remaining.min(MAX_INDEX_BYTES),
            )?;
            remaining -= bytes.len();
            data.push((path, bytes));
        }
    }
    if let Some(shallow) = common.optional_data("shallow", MAX_METADATA_BYTES)? {
        data.push((PathBuf::from("shallow"), shallow));
    }
    if common.entry_exists(OsStr::new("info"))? {
        let info = common.child(OsStr::new("info"), false)?;
        if let Some(exclude) = info.optional_data("exclude", MAX_METADATA_BYTES)? {
            data.push((PathBuf::from("info").join("exclude"), exclude));
        }
    }
    Ok(data)
}

impl Directory {
    fn optional_data(&self, name: &str, limit: usize) -> Result<Option<Vec<u8>>, WorktreeError> {
        let name = OsStr::new(name);
        if !self.entry_exists(name)? {
            return Ok(None);
        }
        bounded_read(self.read_file(name)?, Path::new(name), limit).map(Some)
    }

    #[cfg(unix)]
    fn entry_exists(&self, name: &OsStr) -> Result<bool, WorktreeError> {
        match rustix::fs::statat(&self.file, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(metadata_error(error)),
        }
    }

    #[cfg(windows)]
    fn entry_exists(&self, name: &OsStr) -> Result<bool, WorktreeError> {
        match std::fs::symlink_metadata(self.path.join(name)) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(metadata_error(error)),
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn entry_exists(&self, _name: &OsStr) -> Result<bool, WorktreeError> {
        Err(metadata_error("unsupported platform"))
    }

    #[cfg(unix)]
    fn shared_index_names(&self) -> Result<Vec<OsString>, WorktreeError> {
        use std::os::unix::ffi::OsStringExt as _;
        let entries = rustix::fs::Dir::read_from(&self.file).map_err(metadata_error)?;
        shared_index_names(entries.map(|entry| {
            entry
                .map(|entry| OsString::from_vec(entry.file_name().to_bytes().to_vec()))
                .map_err(metadata_error)
        }))
    }

    #[cfg(windows)]
    fn shared_index_names(&self) -> Result<Vec<OsString>, WorktreeError> {
        let entries = std::fs::read_dir(&self.path).map_err(metadata_error)?;
        shared_index_names(
            entries.map(|entry| entry.map(|entry| entry.file_name()).map_err(metadata_error)),
        )
    }

    #[cfg(not(any(unix, windows)))]
    fn shared_index_names(&self) -> Result<Vec<OsString>, WorktreeError> {
        Err(metadata_error("unsupported platform"))
    }
}

#[cfg(any(unix, windows))]
fn shared_index_names(
    entries: impl Iterator<Item = Result<OsString, WorktreeError>>,
) -> Result<Vec<OsString>, WorktreeError> {
    let mut names = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index >= MAX_DIRECTORY_ENTRIES {
            return Err(metadata_error("too many Git directory entries"));
        }
        let name = entry?;
        let id = name
            .to_str()
            .and_then(|name| name.strip_prefix("sharedindex."));
        if id.is_some_and(|id| {
            matches!(id.len(), 40 | 64)
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        }) {
            if names.len() >= MAX_SHARED_INDEXES {
                return Err(metadata_error("too many Git shared indexes"));
            }
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn metadata_error(error: impl std::fmt::Display) -> WorktreeError {
    WorktreeError::NotStarted(format!("cannot snapshot Git metadata: {error}"))
}
