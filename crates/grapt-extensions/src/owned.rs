//! The documents a user wrote for themselves: the service profile's and the
//! user configuration directory's. Each is opened as an entry of its resolved
//! directory, never through a link, and its origin is decided for that entry
//! while it is still the file that was opened, so the authority found is the
//! authority of the bytes read. A link, or a file inside a repository, is
//! refused.
use super::{decode, legacy_names, CatalogDocument, CatalogEnvironment, CatalogError};
use grapt_plugin::PluginOrigin;
use std::io::Read;
use std::path::Path;

/// The user's own documents, profile first; `None` without a catalog home.
pub fn user_documents(service_root: &Path) -> Result<Option<Vec<CatalogDocument>>, CatalogError> {
    CatalogEnvironment::configured(service_root)?
        .map(|environment| documents_in(&environment))
        .transpose()
}

/// Like [`user_documents`], except a linked configuration file whose bounded
/// decoded object does not define `key` is skipped rather than refusing startup
/// for users who manage dotfiles via symlinks without setting `key`. A link
/// that defines `key` (or cannot be safely inspected) is still refused.
pub fn user_documents_for_key(
    service_root: &Path,
    key: &str,
) -> Result<Option<Vec<CatalogDocument>>, CatalogError> {
    CatalogEnvironment::configured(service_root)?
        .map(|environment| documents_in_for_key(&environment, key))
        .transpose()
}

pub fn documents_in(
    environment: &CatalogEnvironment,
) -> Result<Vec<CatalogDocument>, CatalogError> {
    collect_documents(environment, None)
}

pub fn documents_in_for_key(
    environment: &CatalogEnvironment,
    key: &str,
) -> Result<Vec<CatalogDocument>, CatalogError> {
    collect_documents(environment, Some(key))
}

fn collect_documents(
    environment: &CatalogEnvironment,
    optional_link_key: Option<&str>,
) -> Result<Vec<CatalogDocument>, CatalogError> {
    let mut documents = Vec::new();
    for directory in [&environment.service_root, &environment.config] {
        for path in legacy_names::config_files(directory) {
            let named = |reason: CatalogError| reason.in_document(&path);
            if let Some(document) =
                read_bound(&path, environment, optional_link_key).map_err(named)?
            {
                documents.push(document);
            }
        }
    }
    Ok(documents)
}

fn read_bound(
    path: &Path,
    environment: &CatalogEnvironment,
    optional_link_key: Option<&str>,
) -> Result<Option<CatalogDocument>, CatalogError> {
    let kind = |error: std::io::Error| CatalogError::Unreadable {
        what: "configuration",
        kind: error.kind(),
    };
    let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(CatalogError::NoDirectory);
    };
    let directory = match std::fs::canonicalize(directory) {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(kind(error)),
    };
    let resolved = directory.join(name);
    let file = match open_entry(&directory, name) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(None),
        Err(error) => {
            if let Some(key) = optional_link_key {
                if is_link_error(&error) && linked_file_omits_key(&resolved, key) {
                    return Ok(None);
                }
            }
            return Err(CatalogError::Open(error));
        }
    };
    let opened = same_file::Handle::from_file(file.try_clone().map_err(kind)?).map_err(kind)?;
    // Both the spelling the user wrote and the resolved entry must be theirs:
    // either one inside a repository makes the document the repository's.
    let mut origin = PluginOrigin::UserGlobal;
    for spelling in [path, resolved.as_path()] {
        let found = super::origin::source_origin_below(
            spelling,
            PluginOrigin::UserGlobal,
            &environment.service_root,
            &environment.service_root,
            environment.isolation_ceiling(),
        )?;
        if !super::user_owned(found) {
            origin = found;
        }
    }
    let ceiling = environment.isolation_ceiling();
    if super::origin::written_inside_repository(path, ceiling)? {
        origin = PluginOrigin::Project;
    }
    if same_file::Handle::from_path(&resolved).map_err(kind)? != opened {
        return Err(CatalogError::Replaced);
    }
    let mut bytes = Vec::new();
    file.take(super::DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(kind)?;
    if bytes.len() > super::DOCUMENT_BYTES {
        return Err(CatalogError::DocumentBound);
    }
    Ok(Some(CatalogDocument {
        directory,
        source: resolved.to_string_lossy().into_owned(),
        origin,
        value: decode(&bytes, super::bounds()?)?,
    }))
}

/// Inspect a linked regular file within the ordinary document bound to check
/// whether `key` is completely absent. Any error or ambiguity fails closed
/// (`false`), preserving the link refusal.
fn linked_file_omits_key(path: &Path, key: &str) -> bool {
    let Ok(file) = open_linked_regular(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file
        .take(super::DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > super::DOCUMENT_BYTES
    {
        return false;
    }
    let Ok(bounds) = super::bounds() else {
        return false;
    };
    let Ok(value) = decode(&bytes, bounds) else {
        return false;
    };
    value.get(key).is_none()
}

#[cfg(unix)]
fn open_linked_regular(path: &Path) -> std::io::Result<std::fs::File> {
    use nix::fcntl::{open, OFlag};
    use nix::sys::stat::Mode;
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let file = std::fs::File::from(open(path, flags, Mode::empty())?);
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "linked configuration is not a regular file",
        ))
    }
}

#[cfg(windows)]
fn open_linked_regular(path: &Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new().read(true).open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "linked configuration is not a regular file",
        ))
    }
}

/// The entry `name` of the opened `directory` itself, never through a link,
/// and without waiting on a pipe or device before it is refused.
#[cfg(unix)]
fn open_entry(directory: &Path, name: &std::ffi::OsStr) -> std::io::Result<Option<std::fs::File>> {
    use nix::errno::Errno;
    use nix::fcntl::{open, openat, OFlag};
    use nix::sys::stat::Mode;
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let parent = open(directory, flags | OFlag::O_DIRECTORY, Mode::empty())?;
    let entry = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let file = match openat(&parent, name, flags | entry, Mode::empty()) {
        Ok(file) => std::fs::File::from(file),
        Err(Errno::ENOENT) => return Ok(None),
        Err(Errno::ELOOP) => return Err(linked()),
        Err(error) => return Err(error.into()),
    };
    let opened = file.metadata()?;
    regular(file, &opened)
}

/// The entry `name` of `directory` itself, refusing a link to anywhere else.
#[cfg(windows)]
fn open_entry(directory: &Path, name: &std::ffi::OsStr) -> std::io::Result<Option<std::fs::File>> {
    let path = directory.join(name);
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    // Opens a link itself rather than its target, so a link is seen as one.
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let opened = file.metadata()?;
    if opened.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(linked());
    }
    regular(file, &opened)
}

fn regular(
    file: std::fs::File,
    opened: &std::fs::Metadata,
) -> std::io::Result<Option<std::fs::File>> {
    if opened.is_file() {
        Ok(Some(file))
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "configuration is not a regular file",
        ))
    }
}

const LINK_REFUSAL: &str = "configuration is a link; name the file itself";

fn linked() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, LINK_REFUSAL)
}

fn is_link_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::InvalidInput && error.to_string() == LINK_REFUSAL
}
