use super::preflight::{FutureBackup, MigrationPlan, StoreReadiness, Unreadable};
use super::{Migration, MigrationError, MigrationOutcome};
use grapt_types::{ClockAuthority, MigrationId};
use std::fs::File;
use std::path::{Path, PathBuf};

#[cfg(all(unix, not(target_os = "macos")))]
use std::os::fd::AsRawFd as _;

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt as _;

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

impl DatabaseFileHandle {
    pub(in crate::persistence) fn identity(&self) -> &DatabaseFileIdentity {
        &self.file.identity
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
        // SQLite's Unix VFS resolves Linux /proc/self/fd symlinks to the real
        // filename, so rollback and WAL sidecars are created beside that file.
        // Darwin /dev/fd duplicates the retained descriptor instead; it cannot
        // upgrade a read-only handle and is not a directory for sidecars.
        #[cfg(all(unix, not(target_os = "macos")))]
        let target = {
            let descriptor = self.identity().0.as_file().as_raw_fd();
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let root = "/proc/self/fd";
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let root = "/dev/fd";
            PathBuf::from(format!("{root}/{descriptor}"))
        };
        #[cfg(windows)]
        let target = _display_path.to_path_buf();
        #[cfg(target_os = "macos")]
        let binding = macos_binding::SqliteBinding::new(self.identity())
            .map_err(macos_binding::sqlite_error)?;
        #[cfg(target_os = "macos")]
        let target = binding.target();
        #[cfg(all(test, target_os = "macos"))]
        macos_binding_tests::before_open().map_err(macos_binding::sqlite_error)?;
        let opened = rusqlite::Connection::open_with_flags(
            target,
            flags | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        );
        #[cfg(all(test, target_os = "macos"))]
        macos_binding_tests::after_open().map_err(macos_binding::sqlite_error)?;
        let conn = opened?;
        #[cfg(target_os = "macos")]
        binding
            .validate(self.identity())
            .map_err(macos_binding::sqlite_error)?;
        Ok(conn)
    }
}

/// The file a database path names, with a final file link resolved. SQLite
/// reads and writes, its `-wal` and `-journal` sidecars and the backup must
/// all use the real file: SQLite on Windows would otherwise put sidecars
/// beside the link, where an open through the real path never finds them.
/// An absent path stays as given, for initialization; any other failure to
/// read the path is returned, never mistaken for a path without a link.
pub(in crate::persistence) fn real_database_path(path: &Path) -> Result<PathBuf, std::io::Error> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => std::fs::canonicalize(path),
        Ok(_) => Ok(path.to_path_buf()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(error) => Err(error),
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
    {
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    options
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

pub(super) fn future_backup(path: &Path, metadata: &std::fs::Metadata) -> FutureBackup {
    use super::preflight::{
        BackupCapacity, BackupDirectory, BackupPermissions, CreateBackupFile, WriteBackupFile,
    };

    // `path` is the real file (see `real_database_path`), so the backup and
    // its capacity check land on that file's filesystem.
    let location = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let minimum_free_bytes = metadata.len();
    let directory = match std::fs::read_dir(&location) {
        Ok(_) => BackupDirectory::Readable,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BackupDirectory::Absent,
        Err(_) => BackupDirectory::Unreadable,
    };
    let directory_writable = std::fs::metadata(&location)
        .map(|value| !value.permissions().readonly())
        .unwrap_or(false);
    let capacity = match directory {
        BackupDirectory::Readable => match fs2::available_space(&location) {
            Ok(available) if available >= minimum_free_bytes => BackupCapacity::Sufficient,
            Ok(_) => BackupCapacity::Insufficient,
            Err(_) => BackupCapacity::Unreadable,
        },
        BackupDirectory::Absent | BackupDirectory::Unreadable => BackupCapacity::Unreadable,
    };
    let create_file = if directory_writable {
        CreateBackupFile::Authorized
    } else {
        CreateBackupFile::Refused
    };
    let write_file = if directory_writable {
        WriteBackupFile::Authorized
    } else {
        WriteBackupFile::Refused
    };
    FutureBackup {
        location,
        minimum_free_bytes,
        capacity,
        directory,
        permissions: BackupPermissions {
            create_file,
            write_file,
        },
    }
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
    let backup = future_backup(path, &metadata);
    if backup != authorized.plan.backup {
        return Err(MigrationError::AuthorizedPlanStale);
    }
    if !backup_is_authorized(&backup) {
        return Err(MigrationError::BackupAuthorityRefused);
    }
    Ok(())
}

pub(super) fn validate_authorization(
    path: &Path,
    migrations: &[&dyn Migration],
    pending: &[usize],
    authorized: AuthorizedMigration<'_>,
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
    let observed_backup = future_backup(path, &metadata);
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
        struct Created(PathBuf);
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
            real_database_path(&file.join("store.db")).map_err(|error| error.kind()),
            Err(std::io::ErrorKind::NotADirectory)
        );
        assert_eq!(
            real_database_path(&root.0.join("store.db"))?,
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
