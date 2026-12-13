//! Secure, bounded, atomic filesystem storage for per-workspace project memory.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::UNIX_EPOCH;

use super::{
    MemoryEntry, MemoryError, MemoryFile, MemoryName, MAX_FILE_BYTES, MAX_INDEX_LINES,
    MAX_TOPIC_FILES, MAX_WORKSPACE_BYTES,
};

const MAX_DIR_ENTRIES: usize = 128;
const MAX_RAW_DIR_SCAN: usize = 2_048;
const MAX_TEMP_ATTEMPTS: usize = 32;
const LOCK_FILE_NAME: &str = ".memory.lock";
/// How often, and how many times, a held bucket lock is retried: about five
/// seconds in all, so another process's lock refuses instead of hanging.
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(20);
const LOCK_ATTEMPTS: usize = 250;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static BUCKET_MUTEXES: OnceLock<Mutex<BTreeMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();

struct FileLockGuard(File);

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn bucket_mutex(bucket_dir: &Path) -> Result<Arc<Mutex<()>>, MemoryError> {
    let table = BUCKET_MUTEXES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut guard = table.lock().map_err(|_| MemoryError::BucketLockPoisoned)?;
    if let Some(existing) = guard.get(bucket_dir).and_then(Weak::upgrade) {
        return Ok(existing);
    }
    if guard.len() > 64 {
        guard.retain(|_, weak| weak.strong_count() > 0);
    }
    let fresh = Arc::new(Mutex::new(()));
    guard.insert(bucket_dir.to_path_buf(), Arc::downgrade(&fresh));
    Ok(fresh)
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// Open the final path component itself, never what it links to: `O_NOFOLLOW`
/// on Unix, the reparse point itself on Windows. Callers then refuse a handle
/// whose metadata names a link, so a link swapped in after a check is caught.
fn no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

/// The opened handle names a regular file, not a link or anything else.
fn opened_regular_file(file: &File, path: &Path) -> Result<fs::Metadata, MemoryError> {
    let meta = file.metadata().map_err(MemoryError::Io)?;
    if is_symlink_or_reparse(&meta) {
        return Err(MemoryError::SymlinkRefused {
            path: path.display().to_string(),
        });
    }
    if !meta.is_file() {
        return Err(MemoryError::NotRegularFile {
            path: path.display().to_string(),
        });
    }
    Ok(meta)
}

fn is_internal_entry(name: &str) -> bool {
    name == LOCK_FILE_NAME || name.starts_with(".tmp-")
}

pub(super) fn list(memory_root: &Path, bucket_dir: &Path) -> Result<Vec<MemoryEntry>, MemoryError> {
    if !verify_existing_dirs(memory_root, bucket_dir)? {
        return Ok(Vec::new());
    }
    list_verified(bucket_dir)
}

fn list_verified(bucket_dir: &Path) -> Result<Vec<MemoryEntry>, MemoryError> {
    let mut entries = Vec::new();
    let mut non_internal_seen = 0usize;
    let read_dir = fs::read_dir(bucket_dir).map_err(MemoryError::Io)?;
    for (raw_seen, item) in read_dir.enumerate() {
        if raw_seen >= MAX_RAW_DIR_SCAN {
            return Err(MemoryError::DirectoryScanLimit);
        }
        let item = item.map_err(MemoryError::Io)?;
        let file_name = item.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if is_internal_entry(name_str) {
            continue;
        }
        non_internal_seen = non_internal_seen.saturating_add(1);
        if non_internal_seen > MAX_DIR_ENTRIES {
            return Err(MemoryError::DirectoryScanLimit);
        }
        if !name_str.ends_with(".md") {
            continue;
        }
        let path = bucket_dir.join(name_str);
        let meta = checked_file_metadata(&path)?;
        let Ok(parsed) = MemoryName::parse_file_name(name_str) else {
            continue;
        };
        let bytes = usize::try_from(meta.len()).unwrap_or(usize::MAX);
        entries.push(MemoryEntry {
            name: parsed.as_str().to_owned(),
            bytes,
            updated_ms: modified_ms(&meta),
        });
    }
    entries.sort_by(|left, right| sort_key(&left.name).cmp(&sort_key(&right.name)));
    Ok(entries)
}

pub(super) fn read(
    memory_root: &Path,
    bucket_dir: &Path,
    name: &MemoryName,
) -> Result<Option<MemoryFile>, MemoryError> {
    if !verify_existing_dirs(memory_root, bucket_dir)? {
        return Ok(None);
    }
    let path = bucket_dir.join(name.file_name());
    let Some(file) = open_read_nofollow(&path)? else {
        return Ok(None);
    };
    let meta = opened_regular_file(&file, &path)?;
    let mut bytes = Vec::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(MemoryError::Io)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(MemoryError::FileTooLarge {
            name: name.as_str().to_owned(),
            bytes: bytes.len(),
        });
    }
    let len = bytes.len();
    let content = String::from_utf8(bytes).map_err(|error| MemoryError::InvalidUtf8 {
        name: name.as_str().to_owned(),
        source: error.utf8_error(),
    })?;
    Ok(Some(MemoryFile {
        name: name.as_str().to_owned(),
        bytes: len,
        updated_ms: modified_ms(&meta),
        content,
    }))
}

pub(super) fn write(
    memory_root: &Path,
    bucket_dir: &Path,
    name: &MemoryName,
    content: &str,
) -> Result<MemoryEntry, MemoryError> {
    validate_single_file_bounds(name, content)?;
    let mutex = bucket_mutex(bucket_dir)?;
    let _process_guard = mutex.lock().map_err(|_| MemoryError::BucketLockPoisoned)?;
    ensure_private_dir(memory_root)?;
    ensure_private_dir(bucket_dir)?;
    let _file_lock = acquire_bucket_file_lock(bucket_dir)?;
    sweep_stale_temp_files(bucket_dir)?;
    validate_bucket_quota(bucket_dir, name, content)?;

    let target = bucket_dir.join(name.file_name());
    reject_existing_symlink(&target)?;
    let (tmp_path, mut file) = create_temp_file(bucket_dir)?;
    let write_result = (|| -> Result<(), MemoryError> {
        file.write_all(content.as_bytes())
            .map_err(MemoryError::Io)?;
        file.sync_all().map_err(MemoryError::Io)?;
        Ok(())
    })();
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }
    if let Err(error) = fs::rename(&tmp_path, &target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(MemoryError::Io(error));
    }
    let meta = checked_file_metadata(&target)?;
    Ok(MemoryEntry {
        name: name.as_str().to_owned(),
        bytes: content.len(),
        updated_ms: modified_ms(&meta),
    })
}

pub(super) fn delete(
    memory_root: &Path,
    bucket_dir: &Path,
    name: &MemoryName,
) -> Result<bool, MemoryError> {
    let mutex = bucket_mutex(bucket_dir)?;
    let _process_guard = mutex.lock().map_err(|_| MemoryError::BucketLockPoisoned)?;
    if !verify_existing_dirs(memory_root, bucket_dir)? {
        return Ok(false);
    }
    let _file_lock = acquire_bucket_file_lock(bucket_dir)?;
    remove_checked_file(&bucket_dir.join(name.file_name()))
}

pub(super) fn clear_all(memory_root: &Path, bucket_dir: &Path) -> Result<usize, MemoryError> {
    let mutex = bucket_mutex(bucket_dir)?;
    let _process_guard = mutex.lock().map_err(|_| MemoryError::BucketLockPoisoned)?;
    if !verify_existing_dirs(memory_root, bucket_dir)? {
        return Ok(0);
    }
    let _file_lock = acquire_bucket_file_lock(bucket_dir)?;
    sweep_stale_temp_files(bucket_dir)?;
    let entries = list_verified(bucket_dir)?;
    let mut cleared = 0usize;
    for entry in entries {
        let Ok(name) = MemoryName::parse(&entry.name) else {
            continue;
        };
        if remove_checked_file(&bucket_dir.join(name.file_name()))? {
            cleared = cleared.saturating_add(1);
        }
    }
    Ok(cleared)
}

fn remove_checked_file(target: &Path) -> Result<bool, MemoryError> {
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(MemoryError::SymlinkRefused {
                    path: target.display().to_string(),
                });
            }
            if !meta.file_type().is_file() {
                return Err(MemoryError::NotRegularFile {
                    path: target.display().to_string(),
                });
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(MemoryError::Io(error)),
    }
    match fs::remove_file(target) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(MemoryError::Io(error)),
    }
}

fn acquire_bucket_file_lock(bucket_dir: &Path) -> Result<FileLockGuard, MemoryError> {
    let lock_path = bucket_dir.join(LOCK_FILE_NAME);
    reject_existing_symlink(&lock_path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    no_follow(&mut options);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = match options.open(&lock_path) {
        Ok(file) => file,
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(MemoryError::SymlinkRefused {
                path: lock_path.display().to_string(),
            });
        }
        Err(error) => return Err(MemoryError::Io(error)),
    };
    opened_regular_file(&file, &lock_path)?;
    for attempt in 0..LOCK_ATTEMPTS {
        match file.try_lock() {
            Ok(()) => return Ok(FileLockGuard(file)),
            Err(fs::TryLockError::WouldBlock) => {
                if attempt + 1 < LOCK_ATTEMPTS {
                    std::thread::sleep(LOCK_RETRY);
                }
            }
            Err(fs::TryLockError::Error(error)) => return Err(MemoryError::Io(error)),
        }
    }
    Err(MemoryError::LockBusy {
        path: lock_path.display().to_string(),
    })
}

fn sweep_stale_temp_files(bucket_dir: &Path) -> Result<(), MemoryError> {
    let read_dir = fs::read_dir(bucket_dir).map_err(MemoryError::Io)?;
    for (seen, item) in read_dir.enumerate() {
        if seen >= MAX_RAW_DIR_SCAN {
            break;
        }
        let item = item.map_err(MemoryError::Io)?;
        let file_name = item.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.starts_with(".tmp-") {
            continue;
        }
        let path = bucket_dir.join(name_str);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) {
                    return Err(MemoryError::SymlinkRefused {
                        path: path.display().to_string(),
                    });
                }
                if meta.file_type().is_file() {
                    let _ = fs::remove_file(&path);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(MemoryError::Io(error)),
        }
    }
    Ok(())
}

fn validate_single_file_bounds(name: &MemoryName, content: &str) -> Result<(), MemoryError> {
    if content.len() > MAX_FILE_BYTES {
        return Err(MemoryError::FileTooLarge {
            name: name.as_str().to_owned(),
            bytes: content.len(),
        });
    }
    if name.is_index() {
        let lines = content.lines().count();
        if lines > MAX_INDEX_LINES {
            return Err(MemoryError::IndexTooManyLines { lines });
        }
    }
    Ok(())
}

fn validate_bucket_quota(
    bucket_dir: &Path,
    name: &MemoryName,
    content: &str,
) -> Result<(), MemoryError> {
    let existing = list_verified(bucket_dir)?;
    let mut topic_count = 0usize;
    let mut existing_for_name = 0usize;
    let mut total_bytes = 0usize;
    let mut overwriting = false;
    for entry in &existing {
        total_bytes = total_bytes.saturating_add(entry.bytes);
        if entry.name == name.as_str() {
            overwriting = true;
            existing_for_name = entry.bytes;
        }
        if entry.name != super::MEMORY_INDEX_NAME {
            topic_count = topic_count.saturating_add(1);
        }
    }
    if !name.is_index() && !overwriting && topic_count >= MAX_TOPIC_FILES {
        return Err(MemoryError::TooManyTopicFiles);
    }
    let next_total = total_bytes
        .saturating_sub(existing_for_name)
        .saturating_add(content.len());
    if next_total > MAX_WORKSPACE_BYTES {
        return Err(MemoryError::WorkspaceQuotaExceeded { total: next_total });
    }
    Ok(())
}

fn verify_existing_dirs(memory_root: &Path, bucket_dir: &Path) -> Result<bool, MemoryError> {
    if !verify_dir_if_present(memory_root)? {
        return Ok(false);
    }
    verify_dir_if_present(bucket_dir)
}

fn verify_dir_if_present(path: &Path) -> Result<bool, MemoryError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(MemoryError::SymlinkRefused {
                    path: path.display().to_string(),
                });
            }
            if !meta.file_type().is_dir() {
                return Err(MemoryError::NotDirectory {
                    path: path.display().to_string(),
                });
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(MemoryError::Io(error)),
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), MemoryError> {
    if verify_dir_if_present(path)? {
        return Ok(());
    }
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let _ = verify_dir_if_present(path)?;
            Ok(())
        }
        Err(error) => Err(MemoryError::Io(error)),
    }
}

fn reject_existing_symlink(path: &Path) -> Result<(), MemoryError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(MemoryError::SymlinkRefused {
                    path: path.display().to_string(),
                });
            }
            if !meta.file_type().is_file() {
                return Err(MemoryError::NotRegularFile {
                    path: path.display().to_string(),
                });
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(MemoryError::Io(error)),
    }
}

fn checked_file_metadata(path: &Path) -> Result<fs::Metadata, MemoryError> {
    let meta = fs::symlink_metadata(path).map_err(MemoryError::Io)?;
    if is_symlink_or_reparse(&meta) {
        return Err(MemoryError::SymlinkRefused {
            path: path.display().to_string(),
        });
    }
    if !meta.file_type().is_file() {
        return Err(MemoryError::NotRegularFile {
            path: path.display().to_string(),
        });
    }
    Ok(meta)
}

fn open_read_nofollow(path: &Path) -> Result<Option<File>, MemoryError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) {
                return Err(MemoryError::SymlinkRefused {
                    path: path.display().to_string(),
                });
            }
            if !meta.file_type().is_file() {
                return Err(MemoryError::NotRegularFile {
                    path: path.display().to_string(),
                });
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(MemoryError::Io(error)),
    }
    let mut options = OpenOptions::new();
    options.read(true);
    no_follow(&mut options);
    match options.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            Err(MemoryError::SymlinkRefused {
                path: path.display().to_string(),
            })
        }
        Err(error) => Err(MemoryError::Io(error)),
    }
}

fn create_temp_file(bucket_dir: &Path) -> Result<(PathBuf, File), MemoryError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = bucket_dir.join(format!(".tmp-{pid}-{seq}"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        no_follow(&mut options);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(MemoryError::Io(error)),
        }
    }
    Err(MemoryError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate temporary memory file",
    )))
}

fn modified_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

fn sort_key(name: &str) -> (u8, &str) {
    if name == super::MEMORY_INDEX_NAME {
        (0, name)
    } else {
        (1, name)
    }
}
