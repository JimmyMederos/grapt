//! The names of a database's private migration stage, read without
//! owning it: where the stage lives, which names hold what, and how much
//! room reclaiming what an interrupted owner left there would free.
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(super) const LEASE: &[u8] = b"grapt migration scratch v1\n";
pub(super) const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];
/// Where a volume without hard links builds and verifies its second file
/// before that file takes a published name.
pub(super) const UNPUBLISHED: &str = "unpublished";

/// The private stage this database's migrations use under `root`. A shared
/// backup destination can serve several identically named stores, so a
/// store outside `root` keys its stage by its real path, keeping their
/// leases independent.
pub(super) fn stage_path(db: &Path, root: &Path) -> io::Result<PathBuf> {
    let mut name = db
        .file_name()
        .ok_or_else(|| io::Error::other("the database path names no file"))?
        .to_owned();
    if db.parent() != Some(root) {
        use sha2::Digest;
        let source = db.canonicalize()?;
        let key = sha2::Sha256::digest(source.as_os_str().as_encoded_bytes());
        name.push(format!(".{key:x}"));
    }
    name.push(".migration-stage");
    Ok(root.join(name))
}

/// Bytes that reclaiming this database's interrupted stage under `root`
/// would free: what a killed owner left under a complete lease, judged as
/// the stage's reclamation judges it. A file sharing its data with a
/// published backup or any name outside the stage frees nothing and counts
/// nothing, and neither does anything unreadable. Capacity checks credit
/// it, so a restart after a killed backup filled the volume reaches
/// reclamation instead of refusing for the room its own scratch holds.
pub(super) fn reclaimable(db: &Path, root: &Path) -> u64 {
    stage_path(db, root)
        .and_then(|stage| leftover(&stage))
        .unwrap_or(0)
}

fn leftover(stage: &Path) -> io::Result<u64> {
    let lease = stage.join("lease");
    let mut bytes = Vec::with_capacity(LEASE.len() + 1);
    if present(&lease)?.is_some() && single_link(&lease)? {
        File::open(&lease)?
            .take(LEASE.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
    }
    if bytes != LEASE {
        return Ok(0);
    }
    let Some(unpublished_bytes) = reclaimable_sole(&stage.join(UNPUBLISHED))? else {
        return Ok(0);
    };
    let [copy, owned] = ["copy", "owned"].map(|name| stage.join(name));
    let pair = match (present(&copy)?, present(&owned)?) {
        (Some(meta), Some(_)) => {
            if names(&copy)? != Some(2)
                || names(&owned)? != Some(2)
                || !same_file::is_same_file(&copy, &owned)?
            {
                return Ok(0);
            }
            occupied(&meta)
        }
        (Some(_), None) => match reclaimable_sole(&copy)? {
            Some(size) => size,
            None => return Ok(0),
        },
        (None, Some(_)) => match reclaimable_sole(&owned)? {
            Some(size) => size,
            None => return Ok(0),
        },
        (None, None) => 0,
    };
    let mut total = pair.saturating_add(unpublished_bytes);
    for suffix in SIDECARS {
        let path = sidecar(&copy, suffix);
        if present(&path)?.is_none() {
            continue;
        }
        // Any sidecar without a reclaimable copy, or with a foreign link,
        // causes Directory::reclaim to refuse before freeing anything.
        if pair == 0 {
            return Ok(0);
        }
        let Some(size) = reclaimable_sole(&path)? else {
            return Ok(0);
        };
        total = total.saturating_add(size);
    }
    Ok(total)
}

/// `Ok(Some(0))` when absent, `Ok(Some(bytes))` when a single-link regular file,
/// or `Ok(None)` when a foreign link or non-regular entry blocks reclamation.
fn reclaimable_sole(path: &Path) -> io::Result<Option<u64>> {
    match present(path)? {
        None => Ok(Some(0)),
        Some(meta) if single_link(path)? => Ok(Some(occupied(&meta))),
        Some(_) => Ok(None),
    }
}

pub(super) fn present(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// How many names the regular file at `path` has. A symlink or any other
/// reparse point, or anything else that is not a regular file, has none
/// that are ours.
pub(super) fn names(path: &Path) -> io::Result<Option<u64>> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() {
        return Ok(None);
    }
    #[cfg(unix)]
    return Ok(Some(std::os::unix::fs::MetadataExt::nlink(&meta)));
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(7)
            .custom_flags(0x0200_0000 | 0x0020_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
            .open(path)?;
        file_names(&file)
    }
}

/// How many names an open regular file has, read from its handle.
pub(super) fn file_names(file: &File) -> io::Result<Option<u64>> {
    #[cfg(unix)]
    return file.metadata().map(|meta| {
        meta.is_file()
            .then_some(std::os::unix::fs::MetadataExt::nlink(&meta))
    });
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file)?;
        // FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT
        Ok((info.file_attributes() & (0x10 | 0x400) == 0).then_some(info.number_of_links()))
    }
}

/// A regular file named only here. A symlink, or a hard link to a file named
/// elsewhere, is never ours to remove.
pub(super) fn single_link(path: &Path) -> io::Result<bool> {
    Ok(names(path)? == Some(1))
}

/// The bytes a file occupies on its volume, from its metadata.
pub(super) fn occupied(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::blocks(meta).saturating_mul(512);
    #[cfg(not(unix))]
    meta.len()
}

pub(super) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut sidecar = path.as_os_str().to_owned();
    sidecar.push(suffix);
    PathBuf::from(sidecar)
}
