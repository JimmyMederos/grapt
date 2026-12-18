use super::preflight::{FutureBackup, MigrationPlan, StoreReadiness, Unreadable};
use super::{Migration, MigrationError, MigrationOutcome};
use grapt_types::{ClockAuthority, MigrationId};
use std::fs::File;
use std::path::Path;

#[cfg(all(unix, not(target_os = "macos")))]
use std::os::fd::AsRawFd as _;

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt as _;

#[cfg(windows)]
const FILE_SHARE_READ: u32 = 0x0000_0001;
#[cfg(windows)]
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
#[cfg(windows)]
const FILE_SHARE_DELETE: u32 = 0x0000_0004;

#[cfg(target_os = "macos")]
mod macos_binding;
mod retained;

/// Physical identity carried across owned-open's writable boundaries.
///
/// `same_file::Handle` retains the opened OS handle. Its equality key is the
/// device/inode pair on Unix and the volume serial/file index pair on Windows.
/// On Unix it is built only by [`retained`], so it is the one descriptor this
/// process keeps for the file.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::persistence) struct DatabaseFileIdentity(same_file::Handle);

impl DatabaseFileIdentity {
    /// Whether `path` names this file. On Unix this compares device and inode
    /// by `stat`, without opening the file: closing any descriptor for the
    /// database drops every POSIX lock this process holds on it, SQLite's
    /// included. Windows locks belong to handles, so opening one there is
    /// safe.
    pub(in crate::persistence) fn named_by(&self, path: &Path) -> Result<bool, std::io::Error> {
        #[cfg(unix)]
        {
            Ok(self.matches(&std::fs::metadata(path)?))
        }
        #[cfg(not(unix))]
        {
            Ok(database_file_identity(path)? == *self)
        }
    }

    #[cfg(unix)]
    fn matches(&self, metadata: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        metadata.dev() == self.0.dev() && metadata.ino() == self.0.ino()
    }
}

/// A handle on one database file. Every clone, and every handle this process
/// opens on the same file, shares one descriptor (see [`retained`]), so
/// dropping a handle never closes a descriptor another connection relies on.
#[derive(Debug, Clone)]
pub(in crate::persistence) struct DatabaseFileHandle {
    file: std::sync::Arc<retained::Generation>,
}

impl PartialEq for DatabaseFileHandle {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
}

impl Eq for DatabaseFileHandle {}

impl DatabaseFileHandle {
    pub(super) fn file(&self) -> &File {
        self.identity().0.as_file()
    }
    pub(super) fn fingerprint(&self) -> Result<grapt_types::DatabaseFingerprint, MigrationError> {
        super::fingerprint(self.file()).map(|(_, digest)| digest)
    }

    pub(in crate::persistence) fn identity(&self) -> &DatabaseFileIdentity {
        &self.file.identity
    }

    /// Final components of recovery and publication paths must be regular
    /// files in their own right, even when a link points to the same inode.
    pub(in crate::persistence) fn regular_at(&self, path: &Path) -> std::io::Result<bool> {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() {
            return Ok(false);
        }
        #[cfg(unix)]
        return Ok(self.identity().matches(&metadata));
        #[cfg(not(unix))]
        self.identity().named_by(path)
    }

    /// A Unix descriptor opened at the staging name resolves to a deleted
    /// path after unlink. Reopen the final name while retaining the original
    /// identity, then use the new descriptor for all subsequent VFS opens.
    pub(in crate::persistence) fn published(&self, path: &Path) -> std::io::Result<Self> {
        let file = no_follow_options().open(path)?;
        #[cfg(unix)]
        {
            if !self.identity().matches(&file.metadata()?) {
                // Keep a substituted file with its own generation, if held.
                drop(Self::from_file(file)?);
                return Err(std::io::Error::other("published database was replaced"));
            }
            let identity = DatabaseFileIdentity(same_file::Handle::from_file(file)?);
            self.file
                .published
                .set(identity)
                .map_err(|_| std::io::Error::other("database already published"))?;
            Ok(self.clone())
        }
        #[cfg(not(unix))]
        Self::from_file(file)
    }

    /// Hold `file`, or the descriptor already held for the same file.
    pub(in crate::persistence) fn from_file(file: File) -> Result<Self, std::io::Error> {
        Ok(Self {
            file: retained::adopt(file)?,
        })
    }

    /// Whether the retained handle still has the identity it was opened
    /// with. On Unix this reads it by `fstat` on the retained descriptor; no
    /// descriptor is duplicated or closed (see [`DatabaseFileIdentity::named_by`]).
    pub(in crate::persistence) fn revalidate(&self) -> Result<(), std::io::Error> {
        #[cfg(unix)]
        let same = self
            .identity()
            .matches(&self.identity().0.as_file().metadata()?);
        #[cfg(not(unix))]
        let same = DatabaseFileIdentity(same_file::Handle::from_file(
            self.identity().0.as_file().try_clone()?,
        )?) == *self.identity();
        if same {
            Ok(())
        } else {
            Err(std::io::Error::other(
                "opened database handle changed identity",
            ))
        }
    }

    pub(in crate::persistence) fn open_sqlite(
        &self,
        _display_path: &Path,
        flags: rusqlite::OpenFlags,
    ) -> Result<rusqlite::Connection, rusqlite::Error> {
        #[cfg(unix)]
        let identity = self.file.published.get().unwrap_or_else(|| self.identity());
        // SQLite's Unix VFS resolves Linux /proc/self/fd symlinks to the real
        // filename, so rollback and WAL sidecars are created beside that file.
        // Darwin /dev/fd duplicates the retained descriptor instead; it cannot
        // upgrade a read-only handle and is not a directory for sidecars.
        #[cfg(all(unix, not(target_os = "macos")))]
        let target = {
            let descriptor = identity.0.as_file().as_raw_fd();
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let root = "/proc/self/fd";
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let root = "/dev/fd";
            std::path::PathBuf::from(format!("{root}/{descriptor}"))
        };
        #[cfg(windows)]
        let target = _display_path.to_path_buf();
        #[cfg(target_os = "macos")]
        let binding =
            macos_binding::SqliteBinding::new(identity).map_err(macos_binding::sqlite_error)?;
        #[cfg(target_os = "macos")]
        let target = binding.target();
        #[cfg(all(test, target_os = "macos"))]
        macos_binding_tests::before_open(target).map_err(macos_binding::sqlite_error)?;
        let opened = rusqlite::Connection::open_with_flags(
            target,
            flags | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        );
        #[cfg(all(test, target_os = "macos"))]
        macos_binding_tests::after_open().map_err(macos_binding::sqlite_error)?;
        let conn = opened?;
        #[cfg(target_os = "macos")]
        binding
            .validate(identity)
            .map_err(macos_binding::sqlite_error)?;
        Ok(conn)
    }
}

fn read_options() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Nonblocking, so a path swapped to a FIFO after its `stat` opens at once
    // and is refused as not a file, rather than waiting for a writer. The
    // descriptor is never read or written, so this changes nothing else.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    options
}

fn no_follow_options() -> std::fs::OpenOptions {
    let mut options = read_options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    options
}

/// A handle kept on a backup or scratch file while this process may remove
/// one of its names. Windows refuses to delete a name while any handle on
/// its file lacks FILE_SHARE_DELETE, so without it an interrupted stage could
/// never be reclaimed and an unused backup never discarded. Sharing deletion
/// trusts nothing more: every removal and every use rechecks the held
/// identity at the name first. Readers and SQLite are still admitted.
fn removable_options() -> std::fs::OpenOptions {
    let options = no_follow_options();
    #[cfg(windows)]
    let mut options = options;
    #[cfg(windows)]
    options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    options
}

pub(super) fn recovery_file(path: &Path) -> std::io::Result<DatabaseFileHandle> {
    if !path.symlink_metadata()?.is_file() {
        return Err(std::io::Error::other(
            "rollback point is not a regular file",
        ));
    }
    let handle = DatabaseFileHandle {
        file: retained::open(path, &removable_options())?,
    };
    if !handle.regular_at(path)? {
        return Err(std::io::Error::other("rollback point was replaced"));
    }
    Ok(handle)
}

/// The handle this process holds on the file `path` names, opening the path
/// only when none is held.
pub(in crate::persistence) fn database_file_handle(
    path: &Path,
) -> Result<DatabaseFileHandle, std::io::Error> {
    Ok(DatabaseFileHandle {
        file: retained::open(path, &read_options())?,
    })
}

/// The identity of the file `path` names, read through a handle of its own.
/// Windows only: there a handle's locks are its own, so closing it is safe.
#[cfg(not(unix))]
pub(in crate::persistence) fn database_file_identity(
    path: &Path,
) -> Result<DatabaseFileIdentity, std::io::Error> {
    Ok(DatabaseFileIdentity(same_file::Handle::from_file(
        read_options().open(path)?,
    )?))
}

/// One writable SQLite authority bound to a retained physical file.
///
/// Linux opens through the retained descriptor's procfs symlink. macOS derives
/// the retained vnode's path and rejects any vnode/ancestor replacement across
/// SQLite open, including a substitution restored before the identity check;
pub(in crate::persistence) fn validate_bound_path(
    path: &Path,
    handle: &DatabaseFileHandle,
) -> Result<(), MigrationError> {
    handle.revalidate().map_err(MigrationError::FileIdentity)?;
    if !handle
        .identity()
        .named_by(path)
        .map_err(MigrationError::FileIdentity)?
    {
        return Err(MigrationError::PathIdentityChanged);
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct AuthorizedMigration<'a> {
    pub(super) plan: &'a MigrationPlan,
    pub(super) handle: &'a DatabaseFileHandle,
}

#[derive(Clone, Copy)]
pub(super) enum WritableTarget<'a> {
    Path,
    Bound(&'a DatabaseFileHandle),
    Authorized(AuthorizedMigration<'a>),
}

impl<'a> WritableTarget<'a> {
    pub(super) fn handle(self) -> Option<&'a DatabaseFileHandle> {
        match self {
            Self::Path => None,
            Self::Bound(handle) => Some(handle),
            Self::Authorized(authorized) => Some(authorized.handle),
        }
    }

    pub(super) fn authorization(self) -> Option<AuthorizedMigration<'a>> {
        match self {
            Self::Authorized(authorized) => Some(authorized),
            Self::Path | Self::Bound(_) => None,
        }
    }
}

pub(in crate::persistence) fn apply_authorized_with_clock(
    db_path: &Path,
    engine_version: &str,
    migrations: &[&dyn Migration],
    clock: &dyn ClockAuthority,
    plan: &MigrationPlan,
    handle: &DatabaseFileHandle,
) -> Result<MigrationOutcome, MigrationError> {
    super::apply_inner_with_authorization(
        db_path,
        &plan.backup.location,
        engine_version,
        migrations,
        clock,
        WritableTarget::Authorized(AuthorizedMigration { plan, handle }),
        super::Interrupt::None,
    )
}

fn pending_identities(pending: &[usize], migrations: &[&dyn Migration]) -> Vec<MigrationId> {
    pending
        .iter()
        .map(|index| migrations[*index].id())
        .collect()
}

fn backup_is_authorized(backup: &FutureBackup) -> bool {
    use super::preflight::{BackupCapacity, BackupDirectory, CreateBackupFile, WriteBackupFile};
    matches!(backup.directory, BackupDirectory::Readable)
        && matches!(backup.permissions.create_file, CreateBackupFile::Authorized)
        && matches!(backup.permissions.write_file, WriteBackupFile::Authorized)
        && matches!(backup.capacity, BackupCapacity::Sufficient)
}

pub(super) fn validate_before_sqlite_open(
    path: &Path,
    authorized: AuthorizedMigration<'_>,
) -> Result<(), MigrationError> {
    authorized
        .handle
        .revalidate()
        .map_err(MigrationError::FileIdentity)?;
    if !authorized
        .handle
        .identity()
        .named_by(path)
        .map_err(MigrationError::FileIdentity)?
    {
        return Err(MigrationError::PathIdentityChanged);
    }
    let metadata = path.metadata().map_err(MigrationError::FileIdentity)?;
    let backup = super::preflight::future_backup(path, &metadata);
    if backup != authorized.plan.backup {
        return Err(MigrationError::AuthorizedPlanStale);
    }
    if !backup_is_authorized(&backup) {
        return Err(MigrationError::BackupAuthorityRefused);
    }
    Ok(())
}

/// `staged` is what this run already holds of its backup on that volume,
/// so a staged backup is never counted against the room it was granted.
pub(super) fn validate_authorization(
    path: &Path,
    migrations: &[&dyn Migration],
    pending: &[usize],
    authorized: AuthorizedMigration<'_>,
    staged: u64,
) -> Result<(), MigrationError> {
    let named = authorized
        .handle
        .identity()
        .named_by(path)
        .map_err(MigrationError::FileIdentity)?;
    authorized
        .handle
        .revalidate()
        .map_err(MigrationError::FileIdentity)?;
    if !named {
        return Err(MigrationError::PathIdentityChanged);
    }
    let metadata = path.metadata().map_err(MigrationError::FileIdentity)?;
    let observed_backup = super::preflight::staged_backup(path, &metadata, staged);
    if pending_identities(pending, migrations) != authorized.plan.pending
        || observed_backup != authorized.plan.backup
    {
        return Err(MigrationError::AuthorizedPlanStale);
    }
    if !backup_is_authorized(&observed_backup) {
        return Err(MigrationError::BackupAuthorityRefused);
    }
    Ok(())
}

#[derive(Debug)]
pub(in crate::persistence) struct ReadinessObservation {
    pub readiness: StoreReadiness,
    pub handle: Option<DatabaseFileHandle>,
}

pub(in crate::persistence) fn preflight_observed(path: &Path) -> ReadinessObservation {
    preflight_with_validation(path, super::preflight::Validation::WholeDatabase)
}

/// Inspect metadata and compatibility for an ordinary ready-store open.
/// Historical pages are checked when read; this is not a whole-database audit.
/// Initialization, migration and explicit full inspection retain page validation.
pub fn preflight_metadata_read_only(path: &Path) -> StoreReadiness {
    preflight_metadata_unheld(path)
}

pub fn preflight_read_only(path: &Path) -> StoreReadiness {
    preflight_unheld(path)
}

/// A whole-database classification that retains no handle; see
/// [`classify_unheld`].
pub(in crate::persistence) fn preflight_unheld(path: &Path) -> StoreReadiness {
    classify_unheld(path, super::preflight::Validation::WholeDatabase)
}

/// A metadata classification that retains no handle; see [`classify_unheld`].
pub(in crate::persistence) fn preflight_metadata_unheld(path: &Path) -> StoreReadiness {
    classify_unheld(path, super::preflight::Validation::Metadata)
}

/// A launch-time classification whose page walk is capped by the launch budget.
pub(in crate::persistence) fn preflight_bounded_observed(path: &Path) -> ReadinessObservation {
    preflight_with_validation(path, super::preflight::Validation::LAUNCH_WALK)
}

/// The recovery classification with a witness-sized walk bound.
///
/// Only tests call this: it drives the same recovery path with a bound small
/// enough that a fixture can spend it, which the production budget cannot be
/// made small enough to do.
pub(in crate::persistence) fn preflight_bounded_observation(
    path: &Path,
    operations: i64,
) -> ReadinessObservation {
    preflight_with_validation(
        path,
        super::preflight::Validation::launch_walk_within(operations),
    )
}

pub(in crate::persistence) fn preflight_metadata_observed(path: &Path) -> ReadinessObservation {
    preflight_with_validation(path, super::preflight::Validation::Metadata)
}

/// A classification for a caller that will open the store: the handle opened
/// before it is the one the store must keep. The path is checked against it
/// by [`DatabaseFileIdentity::named_by`], so no second descriptor is opened
/// and closed while SQLite may hold this process's locks on the file. Only
/// when nothing could be held before is the path probed by opening it.
fn preflight_with_validation(
    path: &Path,
    validation: super::preflight::Validation,
) -> ReadinessObservation {
    let before = database_file_handle(path).ok();
    let readiness = super::preflight::preflight_unfenced(path, validation);
    let unchanged = match &before {
        Some(handle) => handle.identity().named_by(path).unwrap_or(false),
        None => database_file_handle(path).is_err(),
    };
    if !unchanged && !matches!(readiness, StoreReadiness::Absent) {
        return ReadinessObservation {
            readiness: StoreReadiness::Unreadable(Unreadable::Replaced),
            handle: None,
        };
    }
    ReadinessObservation {
        readiness,
        handle: before,
    }
}

/// A classification for a caller that keeps no handle: a readiness check, or
/// a check made while this process already has the store open. It opens no
/// descriptor of its own on Unix, where closing one would drop every POSIX
/// lock this process holds on the file; the file is identified by `stat`
/// before and after instead. Windows locks belong to handles, so a handle is
/// safe to open and close there.
fn classify_unheld(path: &Path, validation: super::preflight::Validation) -> StoreReadiness {
    let before = unheld_identity(path);
    let readiness = super::preflight::preflight_unfenced(path, validation);
    if before != unheld_identity(path) && !matches!(readiness, StoreReadiness::Absent) {
        return StoreReadiness::Unreadable(Unreadable::Replaced);
    }
    readiness
}

/// The file `path` names now, or `None` when it names no regular file.
#[cfg(unix)]
fn unheld_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn unheld_identity(path: &Path) -> Option<DatabaseFileIdentity> {
    database_file_identity(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::migration_engine::preflight::{
        BackupCapacity, BackupDirectory, BackupPermissions, CreateBackupFile, WriteBackupFile,
    };

    fn backup(
        directory: BackupDirectory,
        capacity: BackupCapacity,
        create_file: CreateBackupFile,
        write_file: WriteBackupFile,
    ) -> FutureBackup {
        FutureBackup {
            location: std::path::PathBuf::from("backups"),
            minimum_free_bytes: 8,
            capacity,
            directory,
            permissions: BackupPermissions {
                create_file,
                write_file,
            },
        }
    }

    /// The retained open never waits on a FIFO, even one the path names only
    /// after its `stat`: it opens at once and is refused as not a file.
    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_without_blocking_the_open() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let fifo = root.path().join("database.sqlite3");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()?
            .success());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let adopted = read_options().open(&fifo).map(retained::adopt);
            let _ = sender.send(matches!(adopted, Ok(Err(ref error)) if error.kind() == std::io::ErrorKind::InvalidInput));
        });
        let refused = receiver.recv_timeout(std::time::Duration::from_secs(10))?;
        assert!(refused, "a FIFO was not refused as a database file");
        Ok(())
    }

    /// A path through a regular file cannot be read; it must not be taken
    /// for a plain path, while a truly absent path stays usable.
    #[cfg(unix)]
    #[test]
    fn unreadable_paths_refuse_and_absent_paths_stay_as_given() -> Result<(), std::io::Error> {
        /// A directory this test created itself, removed on drop.
        struct Created(std::path::PathBuf);
        impl Drop for Created {
            fn drop(&mut self) {
                let _cleanup = std::fs::remove_dir_all(&self.0);
            }
        }
        let path = std::env::temp_dir().join(format!("grapt-real-path-{}", std::process::id()));
        // Created exclusively: an existing directory fails the test and is
        // never deleted, because only a directory made here gets the guard.
        std::fs::create_dir(&path)?;
        let root = Created(path);
        let file = root.0.join("file");
        std::fs::write(&file, b"")?;
        assert_eq!(
            crate::persistence::log::real_database_path(&file.join("store.db"))
                .map_err(|error| error.kind()),
            Err(std::io::ErrorKind::NotADirectory)
        );
        assert_eq!(
            crate::persistence::log::real_database_path(&root.0.join("store.db"))?,
            root.0.join("store.db")
        );
        Ok(())
    }

    #[test]
    fn backup_authority_keeps_every_refusal_distinct() {
        assert!(!backup_is_authorized(&backup(
            BackupDirectory::Absent,
            BackupCapacity::Unreadable,
            CreateBackupFile::Refused,
            WriteBackupFile::Refused,
        )));
        assert!(!backup_is_authorized(&backup(
            BackupDirectory::Unreadable,
            BackupCapacity::Unreadable,
            CreateBackupFile::Refused,
            WriteBackupFile::Refused,
        )));
        assert!(!backup_is_authorized(&backup(
            BackupDirectory::Readable,
            BackupCapacity::Sufficient,
            CreateBackupFile::Refused,
            WriteBackupFile::Authorized,
        )));
        assert!(!backup_is_authorized(&backup(
            BackupDirectory::Readable,
            BackupCapacity::Sufficient,
            CreateBackupFile::Authorized,
            WriteBackupFile::Refused,
        )));
        assert!(!backup_is_authorized(&backup(
            BackupDirectory::Readable,
            BackupCapacity::Insufficient,
            CreateBackupFile::Authorized,
            WriteBackupFile::Authorized,
        )));
        assert!(backup_is_authorized(&backup(
            BackupDirectory::Readable,
            BackupCapacity::Sufficient,
            CreateBackupFile::Authorized,
            WriteBackupFile::Authorized,
        )));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_binding_tests;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod sqlite_target_tests;
