//! Exclusive new-store initialization through a staged sibling file.
//!
//! The store is created, migrated and committed under a private name beside
//! the final path, closed so every committed page is in the file itself, and
//! only then published at the final path with a link that never replaces an
//! existing file. Until that link the final path does not exist, so a fault
//! or crash at any earlier step leaves nothing a later start would refuse:
//! the next start initializes again. An existing file at the final path is
//! never written, replaced or removed. Existing-user migration is unchanged.
use super::*;
use crate::write::{FreshBoundary, FreshOpenError};
use std::fs::OpenOptions;
use std::path::PathBuf;

/// How many staging names one start tries before refusing. A name is only
/// taken by an earlier crashed attempt whose process id was recycled.
const STAGING_NAMES: u32 = 64;

/// The SQLite sidecars a staging database can leave beside itself.
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];

pub(super) fn initialize_and_open(
    path: &Path,
    engine_version: &str,
    clock: &dyn ClockAuthority,
    ids: &dyn IdAuthority,
    driver: &dyn MigrationDriver,
) -> Result<OwnedEventStore, OwnedOpenError> {
    if path_taken(path)? {
        return Err(conflict(path));
    }
    let staging = Staging::create(path)?;
    let built =
        build(&staging, engine_version, clock, ids, driver).and_then(|()| staging.publish(path));
    if let Err(error) = built {
        staging.discard_after(&error);
        return Err(error);
    }
    driver.hook(OpenHook::BeforeFinalOpen, path)?;
    open_published(path, &staging.handle, engine_version, ids)
}

/// The private file a new store is built in, and the one handle that proves
/// it is still the file this start created.
struct Staging {
    path: PathBuf,
    handle: DatabaseFileHandle,
    directory: PrivateDirectory,
}

// Dropped after the staging file handle, so a Windows deletion pending
// until the last handle closes can finish before we remove the directory.
struct PrivateDirectory {
    path: PathBuf,
    identity: same_file::Handle,
}

impl PrivateDirectory {
    /// Remove inherited grants before creating any files. The well-known
    /// OWNER RIGHTS SID applies to the directory and its children. Pin the
    /// directory against deletion while the system utility sets its ACL.
    #[cfg(windows)]
    fn restrict_access(&self) -> std::io::Result<()> {
        use std::os::windows::{fs::OpenOptionsExt, process::CommandExt};
        use std::process::{Command, Stdio};
        let system = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .filter(|root| root.is_absolute())
            .ok_or_else(|| std::io::Error::other("Windows system root is unavailable"))?;
        let pinned = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(0x0200_0000 | 0x0020_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
            .open(&self.path)?;
        let held = same_file::Handle::from_file(pinned)?;
        if held != self.identity || !self.owns_path()? {
            return Err(std::io::Error::other("staging directory was replaced"));
        }
        let status = Command::new(system.join("System32").join("icacls.exe"))
            .arg(std::path::absolute(&self.path)?)
            .args(["/inheritance:r", "/grant:r", "*S-1-3-4:(OI)(CI)F", "/L"])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() || !self.owns_path()? {
            return Err(std::io::Error::other(
                "cannot restrict the staging directory to its owner",
            ));
        }
        Ok(())
    }

    fn owns_path(&self) -> std::io::Result<bool> {
        Ok(self.path.symlink_metadata()?.is_dir()
            && same_file::Handle::from_path(&self.path)? == self.identity)
    }
}

impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        // SQLite owns its private journals. Never unlink unexpected entries.
        if matches!(self.owns_path(), Ok(true)) {
            let _empty_only = std::fs::remove_dir(&self.path);
        }
    }
}

impl Staging {
    fn create(path: &Path) -> Result<Self, OwnedOpenError> {
        let name = path
            .file_name()
            .ok_or_else(|| publication_error("the store path names no file"))?
            .to_string_lossy()
            .into_owned();
        for attempt in 0..STAGING_NAMES {
            let directory =
                path.with_file_name(format!("{name}.init.{}.{attempt}.d", std::process::id()));
            let builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            let mut builder = builder;
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            match builder.create(&directory) {
                Ok(()) => {
                    let directory_identity = same_file::Handle::from_path(&directory)
                        .map_err(OwnedOpenError::FileIdentity)?;
                    let directory = PrivateDirectory {
                        path: directory,
                        identity: directory_identity,
                    };
                    if !directory
                        .owns_path()
                        .map_err(OwnedOpenError::FileIdentity)?
                    {
                        return Err(OwnedOpenError::PathIdentityChanged);
                    }
                    #[cfg(windows)]
                    directory
                        .restrict_access()
                        .map_err(OwnedOpenError::FileIdentity)?;
                    let staging = directory.path.join("store.db");
                    let created = staging_options()
                        .open(&staging)
                        .map_err(OwnedOpenError::FileIdentity)?;
                    let handle = DatabaseFileHandle::from_file(created)
                        .map_err(OwnedOpenError::FileIdentity)?;
                    return Ok(Self {
                        path: staging,
                        handle,
                        directory,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(OwnedOpenError::FileIdentity(error)),
            }
        }
        Err(publication_error(
            "every staging name beside the store is taken; inspect the leftover \
             `.init.` directories beside the database and move them aside before restarting",
        ))
    }

    /// Link the closed, committed staging file at `path`. The link never
    /// replaces a file: one that appeared meanwhile wins and is kept.
    fn publish(&self, path: &Path) -> Result<(), OwnedOpenError> {
        self.handle
            .revalidate()
            .map_err(OwnedOpenError::FileIdentity)?;
        if !self.names_staging()? {
            return Err(OwnedOpenError::PathIdentityChanged);
        }
        // The last SQLite connection must have closed and checkpointed.
        // Never let a new database inherit a journal from an older file.
        refuse_sidecars(&self.path)?;
        refuse_sidecars(path)?;
        match std::fs::hard_link(&self.path, path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(conflict(path));
            }
            Err(error) => return Err(OwnedOpenError::FileIdentity(error)),
        }
        if !self
            .handle
            .regular_at(path)
            .map_err(OwnedOpenError::FileIdentity)?
        {
            return Err(OwnedOpenError::PathIdentityChanged);
        }
        sync_parent(path)?;
        self.unlink()
    }

    fn names_staging(&self) -> Result<bool, OwnedOpenError> {
        Ok(self
            .directory
            .owns_path()
            .map_err(OwnedOpenError::FileIdentity)?
            && self
                .handle
                .regular_at(&self.path)
                .map_err(OwnedOpenError::FileIdentity)?)
    }

    fn unlink(&self) -> Result<(), OwnedOpenError> {
        if !self.names_staging()? {
            return Err(OwnedOpenError::PathIdentityChanged);
        }
        std::fs::remove_file(&self.path).map_err(OwnedOpenError::FileIdentity)?;
        Ok(())
    }

    /// Remove the unpublished staging file after a failed start, but only
    /// while it is still the file this start created and holds nothing but
    /// what this start wrote. Foreign content is kept for inspection.
    fn discard_after(&self, error: &OwnedOpenError) {
        let foreign = matches!(
            error,
            OwnedOpenError::PostActionNotReady(_) | OwnedOpenError::PathIdentityChanged
        );
        if !foreign {
            let _absent_or_kept = self.unlink();
        }
    }
}

fn refuse_sidecars(path: &Path) -> Result<(), OwnedOpenError> {
    for suffix in SIDECARS {
        if path_taken(&sidecar_of(path, suffix))? {
            return Err(publication_error("a SQLite sidecar exists beside the database; preserve it and recover the original store before initializing"));
        }
    }
    Ok(())
}

fn staging_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Readers and writers may share the retained handle. Deletion is
        // shared too, so the staging name can be removed after publication
        // while the handle still proves the published file is this one.
        options.share_mode(0x0000_0001 | 0x0000_0002 | 0x0000_0004);
    }
    options
}

/// Create, migrate and commit the new store in the staging file, then close
/// it. Every boundary hook names the staging file: it is the only file
/// written before publication.
fn build(
    staging: &Staging,
    engine_version: &str,
    clock: &dyn ClockAuthority,
    ids: &dyn IdAuthority,
    driver: &dyn MigrationDriver,
) -> Result<(), OwnedOpenError> {
    driver.hook(OpenHook::FreshCreated, &staging.path)?;
    if !staging.names_staging()? {
        return Err(OwnedOpenError::PathIdentityChanged);
    }
    refuse_sidecars(&staging.path)?;
    let store = EventStore::open_created_with_authorities(
        &staging.path,
        staging.handle.clone(),
        engine_version,
        clock,
        ids,
        |boundary| {
            let point = match boundary {
                FreshBoundary::SqliteOpened => OpenHook::FreshSqliteOpened,
                FreshBoundary::MigrationRecorded(position) => {
                    OpenHook::FreshMigrationRecorded(position)
                }
                FreshBoundary::BeforeCommit => OpenHook::FreshBeforeCommit,
                FreshBoundary::AfterCommit => OpenHook::FreshAfterCommit,
            };
            driver.hook(point, &staging.path)
        },
    )
    .map_err(|error| match error {
        FreshOpenError::Existing(ExistingOpenError::Identity(error)) => {
            OwnedOpenError::FileIdentity(error)
        }
        FreshOpenError::Existing(ExistingOpenError::Replaced) => {
            OwnedOpenError::PathIdentityChanged
        }
        FreshOpenError::Existing(ExistingOpenError::Sqlite(error))
        | FreshOpenError::Sqlite(error) => OwnedOpenError::Open(WriteError::Sqlite(error)),
        FreshOpenError::Existing(ExistingOpenError::Open(error)) | FreshOpenError::Open(error) => {
            OwnedOpenError::Open(error)
        }
        FreshOpenError::Migration(error) => OwnedOpenError::Migration(error),
        FreshOpenError::NotEmpty | FreshOpenError::ForeignKey => {
            OwnedOpenError::PostActionNotReady(Box::new(preflight_read_only(&staging.path)))
        }
    })?;
    drop(store);
    Ok(())
}

/// Require the same physical file before reading or writing the final store.
fn open_published(
    path: &Path,
    staged: &DatabaseFileHandle,
    engine_version: &str,
    ids: &dyn IdAuthority,
) -> Result<OwnedEventStore, OwnedOpenError> {
    refuse_sidecars(path)?;
    if !staged
        .regular_at(path)
        .map_err(OwnedOpenError::FileIdentity)?
    {
        return Err(OwnedOpenError::PathIdentityChanged);
    }
    let handle = staged
        .published(path)
        .map_err(OwnedOpenError::FileIdentity)?;
    if handle.identity() != staged.identity() {
        return Err(OwnedOpenError::PathIdentityChanged);
    }
    let observation = preflight_metadata_observed(path);
    match observation.readiness {
        StoreReadiness::Ready => {}
        other => return Err(OwnedOpenError::PostActionNotReady(Box::new(other))),
    }
    if require_handle(observation.handle)?.identity() != staged.identity() {
        return Err(OwnedOpenError::PathIdentityChanged);
    }
    let store = open_existing(&StorePath::resolve(path)?, handle, engine_version, ids)?;
    Ok(OwnedEventStore {
        store,
        receipt: OwnedOpenReceipt::Initialized(MigrationOutcome::AlreadyCurrent),
    })
}

fn path_taken(path: &Path) -> Result<bool, OwnedOpenError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(OwnedOpenError::FileIdentity(error)),
    }
}

fn conflict(path: &Path) -> OwnedOpenError {
    OwnedOpenError::InitializationConflict(Box::new(preflight_read_only(path)))
}

fn sidecar_of(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Make the new directory entry durable before the store is handed over.
fn sync_parent(path: &Path) -> Result<(), OwnedOpenError> {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(OwnedOpenError::FileIdentity)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn publication_error(reason: &'static str) -> OwnedOpenError {
    OwnedOpenError::FileIdentity(std::io::Error::other(reason))
}

#[cfg(test)]
mod tests;
