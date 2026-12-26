//! Bounded whole-tree capture. Installation and activation inspect the same bytes.
use super::destination::Parent;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const FILES: usize = 4096;
const BYTES: usize = 64 * 1024 * 1024;
const FILE_BYTES: usize = 16 * 1024 * 1024;
static NEXT: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("plugin filesystem operation refused: {:?}", .0.kind())]
    Io(#[from] std::io::Error),
    #[error("plugin source escaped its root")]
    OutsideRoot(#[source] std::path::StripPrefixError),
    #[error("plugin tree contains a link or reparse point")]
    Linked,
    #[error("plugin cache reached its limit of 128 retained trees; Grapt does not support automatic cache cleanup")]
    CacheLimit,
    #[error("plugin resource path contains a nonportable name")]
    NonportableName,
    #[error("plugin resource path is not UTF-8")]
    PathEncoding,
    #[error("plugin resource path is not portable and bounded")]
    PathBound,
    #[error("plugin resource changed identity or has hard links")]
    FileIdentity,
    #[error("plugin resource changed type or escaped its root")]
    FileTypeOrLocation,
    #[error("plugin source must be a directory")]
    SourceDirectory,
    #[error("plugin tree exceeds depth 32")]
    TreeDepth,
    #[error("plugin directory changed type")]
    DirectoryType,
    #[error("plugin tree exceeds 4096 entries")]
    EntryLimit,
    #[error("plugin resource is not a regular file")]
    SpecialFile,
    #[error("plugin tree exceeds its file or 64 MiB bound")]
    TreeSize,
    #[error("plugin byte count overflowed")]
    ByteOverflow,
    #[error("published plugin tree failed verification")]
    Verification,
}

#[derive(Debug)]
pub(super) struct CapturedFile {
    pub(super) bytes: Vec<u8>,
    pub(super) executable: bool,
}
#[derive(Debug)]
pub struct Snapshot {
    pub(super) files: BTreeMap<String, CapturedFile>,
    pub digest: String,
    pub(super) directories: BTreeSet<String>,
    pub bytes: usize,
}
pub fn unlinked(metadata: &fs::Metadata) -> Result<(), SnapshotError> {
    #[cfg(windows)]
    let linked = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let linked = metadata.file_type().is_symlink();
    if linked {
        return Err(SnapshotError::Linked);
    }
    Ok(())
}
/// The portable, bounded key for `path` under `root`, with its relative path.
fn resource_key<'p>(root: &Path, path: &'p Path) -> Result<(&'p Path, String), SnapshotError> {
    let relative = path
        .strip_prefix(root)
        .map_err(SnapshotError::OutsideRoot)?;
    if relative.components().any(|part| {
        part.as_os_str()
            .to_str()
            .is_none_or(|name| name.contains('\\'))
    }) {
        return Err(SnapshotError::NonportableName);
    }
    let key = relative
        .to_str()
        .ok_or(SnapshotError::PathEncoding)?
        .replace('\\', "/");
    if key.len() > 1024
        || key.contains(':')
        || key.contains('\\')
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(SnapshotError::PathBound);
    }
    Ok((relative, key))
}

/// The opened file is the one `named` described and has no other links.
#[cfg(unix)]
fn single_identity(
    _file: &fs::File,
    opened: &fs::Metadata,
    named: &fs::Metadata,
    _path: &Path,
) -> Result<(), SnapshotError> {
    use std::os::unix::fs::MetadataExt;
    if opened.nlink() != 1 || named.dev() != opened.dev() || named.ino() != opened.ino() {
        return Err(SnapshotError::FileIdentity);
    }
    Ok(())
}

/// The opened file is the one at `path` and has no other links.
#[cfg(windows)]
fn single_identity(
    file: &fs::File,
    _opened: &fs::Metadata,
    _named: &fs::Metadata,
    path: &Path,
) -> Result<(), SnapshotError> {
    if winapi_util::file::information(file)?.number_of_links() != 1
        || same_file::Handle::from_file(file.try_clone()?)? != same_file::Handle::from_path(path)?
    {
        return Err(SnapshotError::FileIdentity);
    }
    Ok(())
}

/// Read one regular file opened inside `root`, refusing one that changed
/// type or identity since `named` was read, or that has hard links.
fn read_contained(
    root: &Path,
    relative: &Path,
    path: &Path,
    named: &fs::Metadata,
) -> Result<CapturedFile, SnapshotError> {
    let opened = crate::source_file::open_contained(root, relative)?;
    let metadata = opened.file.metadata()?;
    unlinked(&metadata)?;
    if !metadata.is_file() || !opened.inside(root)? {
        return Err(SnapshotError::FileTypeOrLocation);
    }
    single_identity(&opened.file, &metadata, named, path)?;
    let executable = executable(&metadata);
    let mut bytes = Vec::new();
    (&opened.file)
        .take(FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(CapturedFile { bytes, executable })
}
impl Snapshot {
    pub fn capture(root: &Path) -> Result<Self, SnapshotError> {
        let meta = fs::symlink_metadata(root)?;
        unlinked(&meta)?;
        if !meta.is_dir() {
            return Err(SnapshotError::SourceDirectory);
        }
        let root = fs::canonicalize(root)?;
        let guard = Parent::open(&root.join(".source-probe"), false)?;
        let mut files = BTreeMap::new();
        let mut directories = BTreeSet::new();
        let mut pending = vec![(root.clone(), 0)];
        let mut total = 0usize;
        let mut entries = 0;
        while let Some((directory, depth)) = pending.pop() {
            if depth > 32 {
                return Err(SnapshotError::TreeDepth);
            }
            let metadata = fs::symlink_metadata(&directory)?;
            unlinked(&metadata)?;
            if !metadata.is_dir() {
                return Err(SnapshotError::DirectoryType);
            }
            for entry in fs::read_dir(&directory)? {
                entries += 1;
                if entries > FILES {
                    return Err(SnapshotError::EntryLimit);
                }
                let path = entry?.path();
                let (relative, key) = resource_key(&root, &path)?;
                let named = fs::symlink_metadata(&path)?;
                unlinked(&named)?;
                if named.is_dir() {
                    directories.insert(key);
                    pending.push((path, depth + 1));
                    continue;
                }
                if !named.is_file() {
                    return Err(SnapshotError::SpecialFile);
                }
                let file = read_contained(&root, relative, &path, &named)?;
                total = total.saturating_add(file.bytes.len());
                if file.bytes.len() > FILE_BYTES || total > BYTES {
                    return Err(SnapshotError::TreeSize);
                }
                files.insert(key, file);
            }
        }
        guard.validate()?;
        Self::from_files(files, directories)
    }
    /// Every acquisition path finalizes through the same package bounds and digest.
    pub(super) fn from_files(
        files: BTreeMap<String, CapturedFile>,
        directories: BTreeSet<String>,
    ) -> Result<Self, SnapshotError> {
        if files.len().saturating_add(directories.len()) > FILES {
            return Err(SnapshotError::EntryLimit);
        }
        for (key, depth) in files
            .keys()
            .map(|key| (key, 33))
            .chain(directories.iter().map(|key| (key, 32)))
        {
            let path = Path::new(key);
            if key.is_empty()
                || key.len() > 1024
                || key.contains([':', '\\'])
                || key.chars().any(char::is_control)
                || path.components().count() > depth
                || path
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err(SnapshotError::PathBound);
            }
        }
        let total = files.values().try_fold(0usize, |total, file| {
            let total = total
                .checked_add(file.bytes.len())
                .ok_or(SnapshotError::ByteOverflow)?;
            if file.bytes.len() > FILE_BYTES || total > BYTES {
                return Err(SnapshotError::TreeSize);
            }
            Ok(total)
        })?;
        let digest = grapt_plugin::claude::tree_digest(
            files
                .iter()
                .map(|(path, file)| (path.as_str(), file.bytes.as_slice(), file.executable)),
        );
        Ok(Self {
            files,
            digest,
            directories,
            bytes: total,
        })
    }
    pub fn bytes(&self, path: &str) -> Option<&[u8]> {
        self.files.get(path).map(|f| f.bytes.as_slice())
    }
    pub(super) fn contains(&self, path: &Path) -> bool {
        let key = path.to_string_lossy().replace('\\', "/");
        key.is_empty()
            || self.directories.contains(&key)
            || self.files.contains_key(&key)
            || self.files.keys().any(|k| k.starts_with(&format!("{key}/")))
    }
    /// Create a fresh, never reused tree. Nothing here deletes an orphan or old generation.
    pub fn publish(&self, config: &Path) -> Result<PathBuf, SnapshotError> {
        let cache = config.join("claude-plugins/cache");
        let probe = Parent::open(&cache.join(".probe"), true)?;
        drop(probe);
        if fs::read_dir(&cache)?.take(129).count() >= 128 {
            return Err(SnapshotError::CacheLimit);
        }
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = cache.join(format!("{}-{}-{serial}", self.digest, std::process::id()));
        Parent::open(&root, false)?.create_directory()?;
        for relative in &self.directories {
            Parent::open(&root.join(relative), true)?.create_directory()?;
        }
        for (relative, captured) in &self.files {
            let parent = Parent::open(&root.join(relative), true)?;
            let mut file = parent.create_file()?;
            file.write_all(&captured.bytes)?;
            readonly(&file, captured.executable)?;
            // One sync after setting the final mode flushes both file data
            // and inode metadata before the parent directory syncs below.
            file.sync_all()?;
        }
        #[cfg(unix)]
        for directory in self
            .directories
            .iter()
            .rev()
            .map(|path| root.join(path))
            .chain([root.clone(), cache.clone(), config.join("claude-plugins")])
        {
            let guard = Parent::open(&directory.join(".sync-probe"), false)?;
            File::open(&directory).and_then(|file| file.sync_all())?;
            guard.validate()?;
        }
        self.verify_published(&root)?;
        Ok(root)
    }

    /// Stream-verify the published tree on disk against `self.digest` using a
    /// fixed 16 KiB buffer instead of re-reading the whole tree into memory.
    fn verify_published(&self, root: &Path) -> Result<(), SnapshotError> {
        let meta = fs::symlink_metadata(root)?;
        unlinked(&meta)?;
        if !meta.is_dir() {
            return Err(SnapshotError::SourceDirectory);
        }
        let root = fs::canonicalize(root)?;
        let guard = Parent::open(&root.join(".source-probe"), false)?;
        let mut files = BTreeMap::new();
        let mut pending = vec![(root.clone(), 0usize)];
        let mut entries = 0usize;
        while let Some((directory, depth)) = pending.pop() {
            if depth > 32 {
                return Err(SnapshotError::TreeDepth);
            }
            let metadata = fs::symlink_metadata(&directory)?;
            unlinked(&metadata)?;
            if !metadata.is_dir() {
                return Err(SnapshotError::DirectoryType);
            }
            for entry in fs::read_dir(&directory)? {
                entries += 1;
                if entries > FILES {
                    return Err(SnapshotError::EntryLimit);
                }
                let path = entry?.path();
                let (relative, key) = resource_key(&root, &path)?;
                if key.chars().any(char::is_control) {
                    return Err(SnapshotError::PathBound);
                }
                let named = fs::symlink_metadata(&path)?;
                unlinked(&named)?;
                if named.is_dir() {
                    pending.push((path, depth + 1));
                    continue;
                }
                if !named.is_file() {
                    return Err(SnapshotError::SpecialFile);
                }
                files.insert(key, (relative.to_path_buf(), path, named));
            }
        }
        let mut digest = grapt_plugin::claude::TreeDigest::new();
        let mut buffer = [0u8; 16 * 1024];
        let mut total = 0usize;
        for (key, (relative, path, named)) in &files {
            let opened = crate::source_file::open_contained(&root, relative)?;
            let metadata = opened.file.metadata()?;
            unlinked(&metadata)?;
            if !metadata.is_file() || !opened.inside(&root)? {
                return Err(SnapshotError::FileTypeOrLocation);
            }
            single_identity(&opened.file, &metadata, named, path)?;
            let expected_len =
                usize::try_from(metadata.len()).map_err(|_| SnapshotError::TreeSize)?;
            if expected_len > FILE_BYTES {
                return Err(SnapshotError::TreeSize);
            }
            total = total
                .checked_add(expected_len)
                .ok_or(SnapshotError::ByteOverflow)?;
            if total > BYTES {
                return Err(SnapshotError::TreeSize);
            }
            let is_exec = executable(&metadata);
            digest.begin_file(key, expected_len as u64);
            let mut reader = (&opened.file).take(expected_len as u64 + 1);
            let mut read_len = 0usize;
            loop {
                let n = match reader.read(&mut buffer) {
                    Ok(n) => n,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error.into()),
                };
                if n == 0 {
                    break;
                }
                read_len = read_len.saturating_add(n);
                if read_len > expected_len {
                    return Err(SnapshotError::Verification);
                }
                digest.update_bytes(&buffer[..n]);
            }
            if read_len != expected_len {
                return Err(SnapshotError::Verification);
            }
            digest.finish_file(is_exec);
        }
        guard.validate()?;
        if digest.finish() != self.digest {
            return Err(SnapshotError::Verification);
        }
        Ok(())
    }
}
#[cfg(unix)]
fn executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o100 != 0
}
#[cfg(not(unix))]
fn executable(_: &fs::Metadata) -> bool {
    false
}
fn readonly(file: &File, executable: bool) -> Result<(), SnapshotError> {
    let mut permissions = file.metadata()?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(if executable { 0o500 } else { 0o400 });
    }
    #[cfg(not(unix))]
    {
        let _ = executable;
        permissions.set_readonly(true);
    }
    file.set_permissions(permissions).map_err(SnapshotError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_stream_verifies_digest_and_detects_tampering(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let nested = source.join("scripts");
        fs::create_dir_all(&nested)?;
        fs::write(source.join("README.md"), b"hello plugin\n")?;
        let payload = vec![b'a'; 40_000];
        let script = nested.join("run.sh");
        fs::write(&script, &payload)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        }

        let snapshot = Snapshot::capture(&source)?;
        let config = temp.path().join("config");
        let published = snapshot.publish(&config)?;
        assert_eq!(Snapshot::capture(&published)?.digest, snapshot.digest);

        // Tampering with the published tree must be caught by stream verification.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let target = published.join("README.md");
            let mut perms = fs::metadata(&target)?.permissions();
            perms.set_mode(0o600);
            fs::set_permissions(&target, perms)?;
            fs::write(&target, b"tampered!\n")?;
            assert!(matches!(
                snapshot.verify_published(&published),
                Err(SnapshotError::Verification)
            ));
        }
        #[cfg(not(unix))]
        {
            fs::write(published.join("extra.txt"), b"tampered!\n")?;
            assert!(matches!(
                snapshot.verify_published(&published),
                Err(SnapshotError::Verification)
            ));
        }
        Ok(())
    }
}
