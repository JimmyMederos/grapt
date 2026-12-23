//! Shared leases for absent read-only mount targets. The last owner removes
//! only the empty directory or unchanged placeholder file this adapter
//! created, including after helper death.
//! Copyright 2025 OpenAI, Apache-2.0.
use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

use crate::SandboxError;

mod file;

const SETUP_BOUND: Duration = Duration::from_secs(3);
const LOCK_RETRY: Duration = Duration::from_millis(1);

/// One registry per user, shared by every Grapt process so leases on the same
/// target meet. It lives under `/var/tmp`, which survives a reboot, so a
/// placeholder left by a crash can still be proven ours and removed later;
/// `/tmp` serves only a host without `/var/tmp`.
pub(super) fn registry() -> Result<PathBuf, SandboxError> {
    let uid = nix::unistd::getuid().as_raw();
    let base = if Path::new("/var/tmp").is_dir() {
        "/var/tmp"
    } else {
        "/tmp"
    };
    let root = PathBuf::from(format!("{base}/grapt-bwrap-targets-{uid}"));
    private_directory(&root, uid)?;
    Ok(root)
}

/// Scope policy IPC to the service profile. The parent remains read-only in
/// the sandbox. Physical mount targets at the same host path still share
/// their inode lease, even if opened by two different profiles.
pub(super) fn ipc_directory(profile: &str) -> Result<PathBuf, SandboxError> {
    if profile.len() != 32 || !profile.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(SandboxError::Invalid(
            "sandbox IPC profile identity is malformed".into(),
        ));
    }
    let path = registry()?.join(profile);
    private_directory(&path, nix::unistd::getuid().as_raw())?;
    Ok(path)
}

fn private_directory(root: &Path, uid: u32) -> Result<(), SandboxError> {
    let mut options = fs::DirBuilder::new();
    use std::os::unix::fs::DirBuilderExt;
    match options.mode(0o700).create(root) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(SandboxError::Preparation(format!(
                "sandbox target registry unavailable: {error}"
            )))
        }
    }
    let metadata =
        fs::symlink_metadata(root).map_err(|e| SandboxError::Preparation(e.to_string()))?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.permissions().mode() & 0o077 != 0 {
        return Err(SandboxError::Preparation(
            "sandbox target registry has an untrusted owner or permissions".into(),
        ));
    }
    Ok(())
}

fn paths(root: &Path, target: &Path) -> (PathBuf, PathBuf) {
    let mut hash = DefaultHasher::new();
    target.hash(&mut hash);
    let name = format!("{:016x}", hash.finish());
    (
        root.join(format!("{name}.state")),
        root.join(format!("{name}.lease")),
    )
}

/// The name a protected path is mounted and recorded at: each symlinked
/// component replaced by the directory it names, missing names kept as
/// given. `on_link` sees each link before it is followed and may refuse it.
pub(super) fn resolved(
    path: &Path,
    mut on_link: impl FnMut(&Path) -> Result<(), SandboxError>,
) -> Result<PathBuf, SandboxError> {
    if path.components().count() >= 128 {
        return Err(SandboxError::Preparation(
            "sandbox protected target exceeds 128 ancestors".into(),
        ));
    }
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => result.push("/"),
            Component::Normal(name) => {
                result.push(name);
                match fs::symlink_metadata(&result) {
                    Ok(metadata) if metadata.is_symlink() => {
                        on_link(&result)?;
                        result = fs::canonicalize(&result).map_err(|e| {
                            SandboxError::Preparation(format!(
                                "sandbox root {} is unavailable: {e}",
                                result.display()
                            ))
                        })?;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(SandboxError::Preparation(format!(
                            "sandbox protected path unavailable: {error}"
                        )))
                    }
                }
            }
            Component::CurDir => {}
            Component::ParentDir if result != Path::new("/") => {
                result.pop();
            }
            _ => {
                return Err(SandboxError::Preparation(
                    "sandbox path escapes its filesystem root".into(),
                ))
            }
        }
    }
    Ok(result)
}

/// `target` under its resolved parent: the name setup recorded, without
/// following a link at the name itself, which is never a placeholder.
fn recorded_name(target: &Path) -> Result<PathBuf, SandboxError> {
    match (target.parent(), target.file_name()) {
        (Some(parent), Some(name)) => Ok(resolved(parent, |_| Ok(()))?.join(name)),
        _ => resolved(target, |_| Ok(())),
    }
}

fn open(path: &Path, create: bool) -> Result<File, std::io::Error> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)
}

fn identity(metadata: &fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn current(file: &File, path: &Path) -> bool {
    match (file.metadata(), fs::symlink_metadata(path)) {
        (Ok(open), Ok(named)) => named.is_file() && identity(&open) == identity(&named),
        _ => false,
    }
}

fn record(target: &Path, metadata: &fs::Metadata) -> String {
    format!(
        "{} {}\n{}",
        metadata.dev(),
        metadata.ino(),
        target.display()
    )
}

/// What a missing protected path is held by while a command runs.
#[derive(Clone, Copy)]
pub(super) enum Placeholder<'a> {
    Directory,
    /// A read-only file of these bytes, for a file other programs read
    /// whenever it exists.
    File(&'a [u8]),
}

/// Whether `target` is still the placeholder `contents` records: the exact
/// directory inode, or a placeholder file's exact inode and bytes.
fn owned(target: &Path, contents: &str) -> bool {
    match file::Record::parse(contents, target) {
        Some(placeholder) => placeholder.owns(target),
        None => fs::symlink_metadata(target)
            .is_ok_and(|metadata| metadata.is_dir() && contents == record(target, &metadata)),
    }
}

/// Replace the registry record with `text`, durably, before the target it
/// describes can be used.
fn publish(guard: &mut File, text: &str) -> Result<(), SandboxError> {
    guard
        .set_len(0)
        .map_err(|e| SandboxError::Preparation(e.to_string()))?;
    guard
        .seek(SeekFrom::Start(0))
        .map_err(|e| SandboxError::Preparation(e.to_string()))?;
    guard
        .write_all(text.as_bytes())
        .map_err(|e| SandboxError::Preparation(e.to_string()))?;
    guard
        .sync_data()
        .map_err(|e| SandboxError::Preparation(e.to_string()))
}

fn try_exclusive(file: &File) -> Result<bool, SandboxError> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(error) => Err(SandboxError::Preparation(format!(
            "sandbox target lock unavailable: {error}"
        ))),
    }
}

fn lock_record(file: &File, deadline: Option<Instant>) -> Result<(), SandboxError> {
    while !try_exclusive(file)? {
        let remaining = deadline
            .map(|end| end.saturating_duration_since(Instant::now()))
            .unwrap_or_default();
        if remaining.is_zero() {
            return Err(SandboxError::Preparation(
                "sandbox target setup is busy".into(),
            ));
        }
        std::thread::sleep(LOCK_RETRY.min(remaining));
    }
    Ok(())
}

fn lock_current_state(
    path: &Path,
    create: bool,
    deadline: Option<Instant>,
) -> Result<Option<File>, SandboxError> {
    loop {
        let guard = match open(path, create) {
            Ok(file) => file,
            Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => {
                return Err(SandboxError::Preparation(format!(
                    "sandbox target ownership unavailable: {error}"
                )))
            }
        };
        lock_record(&guard, deadline)?;
        if current(&guard, path) {
            return Ok(Some(guard));
        }
        if deadline.is_none_or(|end| Instant::now() >= end) {
            return Err(SandboxError::Preparation(
                "sandbox target registry kept changing during setup".into(),
            ));
        }
        // The last closer removed the state before we obtained its lock.
        // Reopen the named inode, with the same setup deadline.
    }
}

/// What a protected name holds when no placeholder setup or teardown is
/// mid-transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetEntry {
    /// Nothing is at the name.
    Absent,
    /// This adapter's still-empty, inode-recorded mount target.
    Placeholder,
    /// A real entry this adapter does not own.
    Present,
}

fn unreadable(error: std::io::Error) -> SandboxError {
    SandboxError::Preparation(format!("sandbox target directory unreadable: {error}"))
}

/// Whether `target` is a populated directory, a non-directory, or absent,
/// without consulting the registry. `None` is an empty directory. A symlink,
/// even dangling or to an empty directory, is never ours and stays real.
fn without_registry(target: &Path) -> Result<Option<TargetEntry>, SandboxError> {
    match fs::symlink_metadata(target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(TargetEntry::Absent))
        }
        Err(error) => return Err(unreadable(error)),
        Ok(metadata) if !metadata.is_dir() => return Ok(Some(TargetEntry::Present)),
        Ok(_) => {}
    }
    match fs::read_dir(target).and_then(|mut entries| entries.next().transpose()) {
        Ok(Some(_)) => Ok(Some(TargetEntry::Present)),
        Ok(None) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Some(TargetEntry::Absent)),
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
            Ok(Some(TargetEntry::Present))
        }
        Err(error) => Err(unreadable(error)),
    }
}

fn lock_shared(file: &File, deadline: Instant) -> Result<(), SandboxError> {
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(SandboxError::Preparation(format!(
                    "sandbox target lock unavailable: {error}"
                )))
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(SandboxError::Preparation(
                "sandbox target setup is busy".into(),
            ));
        }
        std::thread::sleep(LOCK_RETRY.min(remaining));
    }
}

/// Classify `target` against this adapter's registry. Setup creates the
/// state record before the directory and cleanup removes the directory
/// before the record, both under the record's exclusive lock; a shared lock
/// therefore observes a placeholder only whole, never half made or half gone.
/// Repository discovery must not treat our temporary mount target as a new
/// entry while a command is still using it.
pub(super) fn entry(target: &Path) -> Result<TargetEntry, SandboxError> {
    // Ordinary populated repositories never depend on the sandbox registry.
    if let Some(entry) = without_registry(target)? {
        return Ok(entry);
    }
    // Setup records the name beneath symlinked ancestors resolved.
    let target = &recorded_name(target)?;
    let root = registry()?;
    let (state, _) = paths(&root, target);
    let deadline = Instant::now() + SETUP_BOUND;
    loop {
        let guard = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&state)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // The record outlives its placeholder on both ends. Absent
                // before and after the name was seen, it never held this name.
                let seen = without_registry(target)?;
                match fs::symlink_metadata(&state) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(seen.unwrap_or(TargetEntry::Present));
                    }
                    Err(error) => {
                        return Err(SandboxError::Preparation(format!(
                            "sandbox target ownership unavailable: {error}"
                        )))
                    }
                    Ok(_) => {}
                }
                if Instant::now() >= deadline {
                    return Err(SandboxError::Preparation(
                        "sandbox target registry kept changing during setup".into(),
                    ));
                }
                continue;
            }
            Err(error) => {
                return Err(SandboxError::Preparation(format!(
                    "sandbox target ownership unavailable: {error}"
                )))
            }
        };
        lock_shared(&guard, deadline)?;
        if !current(&guard, &state) {
            // Cleanup unlinked the record before we held its lock.
            if Instant::now() >= deadline {
                return Err(SandboxError::Preparation(
                    "sandbox target registry kept changing during setup".into(),
                ));
            }
            continue;
        }
        return locked_entry(target, guard);
    }
}

/// With the record's shared lock held, no lifecycle step can interleave.
fn locked_entry(target: &Path, mut guard: File) -> Result<TargetEntry, SandboxError> {
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.is_dir() => metadata,
        Ok(_) => return Ok(TargetEntry::Present),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TargetEntry::Absent)
        }
        Err(error) => {
            return Err(SandboxError::Preparation(format!(
                "sandbox target unavailable: {error}"
            )))
        }
    };
    let mut contents = String::new();
    Read::take(&mut guard, 33000)
        .read_to_string(&mut contents)
        .map_err(|error| {
            SandboxError::Preparation(format!("sandbox target ownership unreadable: {error}"))
        })?;
    if contents != record(target, &metadata) {
        return Ok(TargetEntry::Present);
    }
    // A user may still fill or replace a recorded directory; that is theirs.
    match without_registry(target)? {
        Some(entry) => Ok(entry),
        None if fs::symlink_metadata(target)
            .is_ok_and(|named| named.is_dir() && identity(&named) == identity(&metadata)) =>
        {
            Ok(TargetEntry::Placeholder)
        }
        None => Ok(TargetEntry::Present),
    }
}

pub(super) struct Target {
    target: PathBuf,
    state: PathBuf,
    lease: PathBuf,
    file: File,
}

impl Target {
    pub fn lease_path(&self) -> &Path {
        &self.lease
    }

    pub fn acquire(
        root: &Path,
        target: &Path,
        create: Option<Placeholder<'_>>,
    ) -> Result<Option<Self>, SandboxError> {
        Self::acquire_within(root, target, create, Some(Instant::now() + SETUP_BOUND))
    }

    fn acquire_within(
        root: &Path,
        target: &Path,
        create: Option<Placeholder<'_>>,
        deadline: Option<Instant>,
    ) -> Result<Option<Self>, SandboxError> {
        let (state, lease) = paths(root, target);
        let Some(mut guard) = lock_current_state(&state, create.is_some(), deadline)? else {
            return Ok(None);
        };
        let file = open(&lease, true).map_err(|e| SandboxError::Preparation(e.to_string()))?;
        file.try_lock_shared().map_err(|e| {
            SandboxError::Preparation(format!("sandbox target lease unavailable: {e}"))
        })?;
        if create.is_some() {
            let mut previous = String::new();
            Read::take(&mut guard, 33000)
                .read_to_string(&mut previous)
                .map_err(|e| {
                    SandboxError::Preparation(format!("sandbox target ownership unreadable: {e}"))
                })?;
            // Absence was observed before this lock. A concurrent launch may
            // have published the placeholder since: join its lease, never
            // replace a target another namespace may already mount.
            match fs::symlink_metadata(target) {
                Ok(_) if owned(target, &previous) => {
                    return Ok(Some(Self {
                        target: target.into(),
                        state,
                        lease,
                        file,
                    }));
                }
                Ok(_) => {
                    return Err(SandboxError::Preparation(
                        "sandbox missing target changed: it now exists".into(),
                    ))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(SandboxError::Preparation(format!(
                        "sandbox missing target unavailable: {error}"
                    )))
                }
            }
            // The target is absent and setup and cleanup hold this lock, so
            // nothing mounts or is creating the recorded placeholder; only
            // its staging or aside names from an interrupted run remain.
            if let Some(stale) = file::Record::parse(&previous, target) {
                stale.remove(target)?;
            }
        }
        match create {
            Some(Placeholder::Directory) => {
                fs::create_dir(target).map_err(|e| {
                    SandboxError::Preparation(format!("sandbox missing target changed: {e}"))
                })?;
                let metadata = fs::symlink_metadata(target)
                    .map_err(|e| SandboxError::Preparation(e.to_string()))?;
                publish(&mut guard, &record(target, &metadata))?;
            }
            Some(Placeholder::File(contents)) => {
                file::create(target, contents, |text| publish(&mut guard, text))?;
            }
            None => {
                let mut contents = String::new();
                Read::take(&mut guard, 33000)
                    .read_to_string(&mut contents)
                    .map_err(|e| SandboxError::Preparation(e.to_string()))?;
                // A placeholder file whose setup stopped before it was linked
                // still owns its staging name, so cleanup must reach it.
                let stranded = file::Record::parse(&contents, target).is_some()
                    && fs::symlink_metadata(target)
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                if !stranded && !owned(target, &contents) {
                    return Ok(None);
                }
            }
        }
        Ok(Some(Self {
            target: target.into(),
            state,
            lease,
            file,
        }))
    }

    fn clean(&self) -> Result<(), SandboxError> {
        let mut guard = match open(&self.state, false) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(SandboxError::Preparation(error.to_string())),
        };
        // Release our lease before trying setup/cleanup serialization.
        // The last concurrent closer can then clean after earlier closers.
        self.file
            .unlock()
            .map_err(|e| SandboxError::Preparation(e.to_string()))?;
        // Wait out a setup, a classifier or another closer instead of
        // stranding the target: whoever holds the record never waits on a
        // lease, and our lease is already released, so this cannot deadlock.
        // A closer that met our lease gave up; the last closer must not.
        lock_record(&guard, Some(Instant::now() + SETUP_BOUND))?;
        if !current(&guard, &self.state) {
            return Ok(());
        }
        // An active child retains the target. Its last owner retries cleanup;
        // never unlink a mount point another namespace still uses.
        if !try_exclusive(&self.file)? {
            return Ok(());
        }
        // Bubblewrap's namespace init also holds a POSIX read lock. A killed
        // helper releases its flock before its namespace has necessarily died;
        // take the conflicting write lock before unlinking anything. During
        // startup it also prevents init from accepting a now-removed target.
        let native = nix::libc::flock {
            l_type: nix::libc::F_WRLCK as i16,
            l_whence: nix::libc::SEEK_SET as i16,
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        match nix::fcntl::fcntl(&self.file, nix::fcntl::FcntlArg::F_SETLK(&native)) {
            Ok(_) => {}
            Err(nix::errno::Errno::EACCES | nix::errno::Errno::EAGAIN) => {
                return Err(SandboxError::Preparation(
                    "sandbox namespace still holds a protected target".into(),
                ));
            }
            Err(error) => {
                return Err(SandboxError::Preparation(format!(
                    "sandbox native target lease unavailable: {error}"
                )));
            }
        }
        let mut contents = String::new();
        Read::take(&mut guard, 33000)
            .read_to_string(&mut contents)
            .map_err(|e| SandboxError::Preparation(e.to_string()))?;
        if let Some(placeholder) = file::Record::parse(&contents, &self.target) {
            placeholder.remove(&self.target)?;
            if fs::symlink_metadata(&self.target).is_ok() {
                return Ok(());
            }
        } else {
            match fs::symlink_metadata(&self.target) {
                Ok(_) if owned(&self.target, &contents) => {
                    // Nonrecursive: real user data, replacements and aliases survive.
                    fs::remove_dir(&self.target).map_err(|e| {
                        SandboxError::Preparation(format!("sandbox target cleanup failed: {e}"))
                    })?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Ok(()),
            }
        }
        guard
            .set_len(0)
            .map_err(|e| SandboxError::Preparation(e.to_string()))?;
        guard
            .seek(SeekFrom::Start(0))
            .map_err(|e| SandboxError::Preparation(e.to_string()))?;
        if current(&self.file, &self.lease) {
            fs::remove_file(&self.lease).map_err(|e| SandboxError::Preparation(e.to_string()))?;
        }
        if current(&guard, &self.state) {
            fs::remove_file(&self.state).map_err(|e| SandboxError::Preparation(e.to_string()))?;
        }
        Ok(())
    }
}

/// The trusted PID 1 retains POSIX read locks until its namespace exits.
/// Bubblewrap forbids --lock-file with --as-pid-1. Read-only, close-on-exec
/// descriptors let this helper own the same cleanup fence without exposing
/// writable registry handles to the command it spawns. It runs only inside
/// the contained helper after bwrap installed its namespaces, so every
/// failure here is a `SandboxError::Helper`.
pub(super) fn native_ready(paths: &[String]) -> Result<Vec<File>, SandboxError> {
    if paths.len() > crate::MAX_POLICY_PATHS {
        return Err(SandboxError::Helper(
            "sandbox native lease count exceeds bound".into(),
        ));
    }
    let native = nix::libc::flock {
        l_type: nix::libc::F_RDLCK as i16,
        l_whence: nix::libc::SEEK_SET as i16,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    let mut leases = Vec::with_capacity(paths.len());
    for path in paths {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path)
            .map_err(|error| {
                SandboxError::Helper(format!("sandbox native lease absent: {error}"))
            })?;
        if !current(&file, Path::new(path)) {
            return Err(SandboxError::Helper(
                "sandbox native lease changed before startup".into(),
            ));
        }
        nix::fcntl::fcntl(&file, nix::fcntl::FcntlArg::F_SETLK(&native)).map_err(|error| {
            SandboxError::Helper(format!("sandbox native lease unavailable: {error}"))
        })?;
        if !current(&file, Path::new(path)) {
            return Err(SandboxError::Helper(
                "sandbox native lease changed during startup".into(),
            ));
        }
        leases.push(file);
    }
    Ok(leases)
}

impl Drop for Target {
    fn drop(&mut self) {
        let _cleaned = self.clean();
    }
}

/// Called by the existing process owner after it has reaped a helper. A killed
/// helper releases its leases in the kernel, even when Rust destructors did not run.
pub(super) fn cleanup(paths: &[PathBuf]) -> Result<(), SandboxError> {
    let root = registry()?;
    for path in paths {
        // Setup acquired each target at its resolved name. A link that no
        // longer resolves reaches nothing setup made, so its literal
        // ancestors are all that remain to sweep.
        let path = resolved(path, |_| Ok(())).unwrap_or_else(|_| path.clone());
        for (depth, ancestor) in path.ancestors().enumerate() {
            if depth >= 128 {
                return Err(SandboxError::Preparation(
                    "sandbox protected target exceeds 128 ancestors".into(),
                ));
            }
            if let Some(target) = Target::acquire_within(&root, ancestor, None, None)? {
                target.clean()?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SandboxError;

    #[test]
    fn a_concurrent_launch_joins_a_live_placeholder_without_unlinking_it(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::DirBuilderExt;
        let root = std::env::temp_dir().join(format!("grapt-target-join-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let registry = root.join("registry");
        fs::DirBuilder::new().mode(0o700).create(&registry)?;
        let target = root.join("commondir");
        let placeholder = Some(Placeholder::File(b".\n"));
        let first = Target::acquire(&registry, &target, placeholder)?.ok_or("first lease")?;
        let inode = fs::symlink_metadata(&target)?.ino();
        // A second launch that saw the target absent before the lock.
        let second = Target::acquire(&registry, &target, placeholder)?.ok_or("second lease")?;
        assert_eq!(fs::symlink_metadata(&target)?.ino(), inode);
        drop(second);
        assert_eq!(fs::symlink_metadata(&target)?.ino(), inode);
        drop(first);
        assert!(fs::symlink_metadata(&target).is_err());
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn worktree_config_published_during_a_lease_survives_cleanup(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let registry = root.join("registry");
        fs::create_dir(&registry)?;
        let path = root.join("config.worktree");
        let lease = Target::acquire(&registry, &path, Some(Placeholder::File(b"")))?
            .ok_or("missing worktree lease")?;
        assert!(fs::read(&path)?.is_empty());
        let replacement = root.join("replacement");
        fs::write(&replacement, b"[core]\n")?;
        fs::rename(replacement, &path)?;
        drop(lease);
        assert_eq!(fs::read(path)?, b"[core]\n");
        Ok(())
    }

    #[test]
    fn concurrent_launches_acquire_and_drop_targets_during_registry_churn(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("grapt-target-churn-{}", std::process::id()));
        private_directory(&root, nix::unistd::getuid().as_raw())?;
        let registry = root.join("registry");
        fs::create_dir(&registry)?;
        let path = root.join("protected");
        let placeholder = Some(Placeholder::Directory);
        let start = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            let workers = (0..3)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        for _ in 0..300 {
                            let target = Target::acquire(&registry, &path, placeholder)?
                                .ok_or_else(|| {
                                    SandboxError::Preparation("target lease was lost".into())
                                })?;
                            assert!(path.is_dir(), "a held placeholder disappeared");
                            drop(target);
                        }
                        Ok::<(), SandboxError>(())
                    })
                })
                .collect::<Vec<_>>();
            for worker in workers {
                worker.join().map_err(|_| {
                    SandboxError::Preparation("target worker panicked".to_owned())
                })??;
            }
            Ok::<(), SandboxError>(())
        })?;
        // The process owner performs a sweep when a closer meets contention.
        if let Some(stranded) = Target::acquire(&registry, &path, None)? {
            stranded.clean()?;
        }
        assert!(!path.try_exists()?);
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// A second command below a repository must still protect that repository
    /// while the first one's placeholder stands at its own `.git`.
    #[test]
    fn a_held_git_name_never_hides_the_repository_above_it(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let (repository, workspace) = (root.join("repo"), root.join("repo/sub"));
        fs::create_dir_all(repository.join(".git/hooks"))?;
        fs::create_dir(&workspace)?;
        let inputs = crate::plan::PlanInputs {
            service_root: root.join("service"),
            config_dir: root.join("config"),
            home_dir: root.join("home"),
            documents: Vec::new(),
            document_paths: Vec::new(),
            instruction_files: Vec::new(),
        };
        let held = Some(Placeholder::Directory);
        let _lease = Target::acquire(&registry()?, &workspace.join(".git"), held)?;
        let plan = crate::plan::Plan::read(&workspace, &inputs)?.ok_or("isolation is off")?;
        let protected = plan.policy().protected_paths;
        for control in [&repository, &workspace].map(|owner| owner.join(".git/hooks")) {
            assert!(protected.contains(&control), "{control:?}: {protected:?}");
        }
        Ok(())
    }

    fn scratch(name: &str) -> Result<PathBuf, SandboxError> {
        let root = std::env::temp_dir().join(format!("grapt-target-{name}-{}", std::process::id()));
        private_directory(&root, nix::unistd::getuid().as_raw())?;
        Ok(root)
    }

    /// Setup holds the record's lock from `create_dir` until its record is
    /// published. A reader in between must wait, never call it a real entry.
    #[test]
    fn a_placeholder_mid_creation_is_never_a_real_directory(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("mid-create")?;
        let target = root.join("grapt.jsonc");
        let (state, _) = paths(&registry()?, &target);
        let deadline = Some(Instant::now() + SETUP_BOUND);
        let mut guard = lock_current_state(&state, true, deadline)?.ok_or("state lock")?;
        fs::create_dir(&target)?;
        let publisher = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let metadata = fs::symlink_metadata(&target)
                .map_err(|e| SandboxError::Preparation(e.to_string()))?;
            publish(&mut guard, &record(&target, &metadata))
        });
        let seen = entry(&root.join("grapt.jsonc"));
        publisher
            .join()
            .map_err(|_| SandboxError::Preparation("publisher panicked".into()))??;
        assert_eq!(seen?, TargetEntry::Placeholder);
        fs::remove_dir(root.join("grapt.jsonc"))?;
        fs::remove_file(&state)?;
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// Cleanup removes the directory, then its record, under the record's
    /// lock. A reader that saw the directory converges on absence.
    #[test]
    fn a_placeholder_mid_removal_is_absent_not_a_real_directory(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("mid-remove")?;
        let registry = registry()?;
        let target = root.join("grapt.jsonc");
        let lease = Target::acquire(&registry, &target, Some(Placeholder::Directory))?
            .ok_or("placeholder lease")?;
        assert_eq!(entry(&target)?, TargetEntry::Placeholder);
        let (state, lease_path) = paths(&registry, &target);
        let deadline = Some(Instant::now() + SETUP_BOUND);
        let guard = lock_current_state(&state, false, deadline)?.ok_or("state lock")?;
        let remover = std::thread::spawn({
            let target = target.clone();
            move || {
                std::thread::sleep(Duration::from_millis(200));
                fs::remove_dir(&target)?;
                fs::remove_file(&lease_path)?;
                fs::remove_file(&state)?;
                drop(guard);
                Ok::<(), std::io::Error>(())
            }
        });
        let seen = entry(&target);
        remover
            .join()
            .map_err(|_| SandboxError::Preparation("remover panicked".into()))??;
        assert_eq!(seen?, TargetEntry::Absent);
        drop(lease);
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// Only the exact recorded, empty inode is ours. A user's directory,
    /// file or FIFO at a name with a stale record stays a real entry.
    #[test]
    fn user_entries_at_a_recorded_name_stay_real() -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("user-entry")?;
        let registry = registry()?;
        let target = root.join("grapt.jsonc");
        assert_eq!(entry(&target)?, TargetEntry::Absent);
        fs::create_dir(&target)?;
        assert_eq!(
            entry(&target)?,
            TargetEntry::Present,
            "unrecorded empty directory"
        );
        fs::remove_dir(&target)?;
        let lease = Target::acquire(&registry, &target, Some(Placeholder::Directory))?
            .ok_or("placeholder lease")?;
        fs::write(target.join("user"), "data")?;
        assert_eq!(
            entry(&target)?,
            TargetEntry::Present,
            "populated placeholder"
        );
        fs::remove_file(target.join("user"))?;
        // Replace the recorded inode while the record still names the old
        // one. Both exist at once, so the replacement cannot reuse its number.
        fs::create_dir(root.join("replacement"))?;
        fs::remove_dir(&target)?;
        fs::rename(root.join("replacement"), &target)?;
        assert_eq!(entry(&target)?, TargetEntry::Present, "replaced directory");
        fs::remove_dir(&target)?;
        nix::unistd::mkfifo(&target, nix::sys::stat::Mode::S_IRWXU)?;
        assert_eq!(entry(&target)?, TargetEntry::Present, "FIFO");
        fs::remove_file(&target)?;
        std::os::unix::fs::symlink(root.join("missing"), &target)?;
        assert_eq!(entry(&target)?, TargetEntry::Present, "dangling symlink");
        fs::remove_file(&target)?;
        fs::create_dir(root.join("empty"))?;
        std::os::unix::fs::symlink(root.join("empty"), &target)?;
        assert_eq!(
            entry(&target)?,
            TargetEntry::Present,
            "symlink to empty dir"
        );
        fs::remove_file(&target)?;
        fs::remove_dir(root.join("empty"))?;
        drop(lease);
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// Setup records a placeholder at its resolved name. Classification and
    /// the owner's sweep reached through a symlinked ancestor (a linked
    /// workspace or home) must find the same record.
    #[test]
    fn a_placeholder_under_a_symlinked_ancestor_is_classified_and_swept(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("linked-ancestor")?;
        let registry = registry()?;
        let real = root.join("real");
        fs::create_dir(&real)?;
        let linked = root.join("linked");
        std::os::unix::fs::symlink(&real, &linked)?;
        for placeholder in [Placeholder::Directory, Placeholder::File(b"")] {
            let target = Target::acquire(&registry, &real.join(".netrc"), Some(placeholder))?
                .ok_or("placeholder lease")?;
            if matches!(placeholder, Placeholder::Directory) {
                assert_eq!(
                    entry(&linked.join(".netrc"))?,
                    TargetEntry::Placeholder,
                    "a placeholder seen through a linked ancestor became a real entry"
                );
            }
            // A killed helper never ran its destructor: its lease is free
            // but the placeholder and record remain.
            target.file.unlock()?;
            std::mem::forget(target);
            cleanup(&[linked.join(".netrc")])?;
            assert!(
                !real.join(".netrc").try_exists()?,
                "the sweep through a linked ancestor stranded the placeholder"
            );
        }
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// A closer that met another lease gives up while still holding the
    /// record. The last closer must wait for that record, not fail and
    /// strand the placeholder.
    #[test]
    fn the_last_closer_waits_out_a_departing_closer() -> Result<(), Box<dyn std::error::Error>> {
        let root = scratch("closer-contention")?;
        let registry = registry()?;
        let target = root.join("grapt.jsonc");
        let lease = Target::acquire(&registry, &target, Some(Placeholder::Directory))?
            .ok_or("placeholder lease")?;
        let (state, _) = paths(&registry, &target);
        let departing = lock_current_state(&state, false, Some(Instant::now() + SETUP_BOUND))?
            .ok_or("state lock")?;
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(departing);
        });
        drop(lease);
        release
            .join()
            .map_err(|_| SandboxError::Preparation("releaser panicked".into()))?;
        assert!(
            !target.try_exists()?,
            "the last closer stranded its placeholder behind a departing closer"
        );
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_malformed_ipc_profile_is_invalid_request_input() -> Result<(), Box<dyn std::error::Error>>
    {
        let error = crate::linux::Bwrap::ipc_directory("short")
            .err()
            .ok_or("a malformed profile must be refused")?;
        assert!(matches!(error, SandboxError::Invalid(_)), "{error:?}");
        assert_eq!(error.message(), "sandbox IPC profile identity is malformed");
        Ok(())
    }

    #[test]
    fn a_contained_helper_lease_failure_is_a_helper_failure(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // native_ready runs inside the contained helper after bwrap installed
        // its namespaces, so a lease that cannot be opened is a helper failure.
        let absent =
            std::env::temp_dir().join(format!("grapt-native-lease-absent-{}", std::process::id()));
        let error = native_ready(&[absent.to_str().ok_or("temp path is not UTF-8")?.to_owned()])
            .err()
            .ok_or("an absent native lease must be refused")?;
        assert!(matches!(error, SandboxError::Helper(_)), "{error:?}");
        Ok(())
    }
}
