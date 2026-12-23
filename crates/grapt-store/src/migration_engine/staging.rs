//! A single private, leased scratch directory per database. Before any
//! SQLite writes, pin the new file under a second name where hard links exist.
//! After process death, only what an interrupted owner can leave behind in
//! that directory is reclaimable: the copy, its pin, their SQLite sidecars,
//! a second copy that was never published, and an incomplete lease in an
//! otherwise empty directory. A migration never cleans up a published backup;
//! deleting a Session does, through [`discard`], since each still holds it.
use super::scratch::{
    file_names, names, occupied, present, sidecar, single_link, stage_path, LEASE, SIDECARS,
    UNPUBLISHED,
};
use super::{
    authority::DatabaseFileHandle, preflight, BackupReceipt, MigrationError, RecoveryEvidence,
};
use grapt_types::{BackupId, ClockAuthority};
use rusqlite::{backup::StepResult, Connection, OpenFlags};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

#[cfg(any(windows, test))]
pub(super) mod access;
mod published;
use published::Published;

const PAGES_PER_STEP: i32 = 256;

struct Directory {
    path: PathBuf,
    identity: same_file::Handle,
    lease: same_file::Handle,
}

impl Directory {
    fn acquire(path: PathBuf) -> io::Result<Self> {
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let mut builder = builder;
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if !path.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("migration staging directory was replaced"));
        }
        let identity = same_file::Handle::from_path(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if path.metadata()?.permissions().mode() & 0o077 != 0 {
                return Err(io::Error::other(
                    "migration staging directory is not private",
                ));
            }
        }
        let lock = path.join("lease");
        // An owner killed between creating the directory and completing its
        // lease leaves no lease, or an empty or partial one, and nothing
        // else: it syncs the whole lease before creating any scratch file.
        // An incomplete lease beside other files never authorizes removing
        // them.
        if present(&lock)?.is_none() && holds_scratch(&path)? {
            return Err(unleased());
        }
        let mut file = match private_file(&lock) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if !single_link(&lock)? {
                    return Err(io::Error::other("invalid migration lease"));
                }
                existing_file(&lock)?
            }
            Err(error) => return Err(error),
        };
        file.try_lock()
            .map_err(|error| io::Error::other(format!("cannot own migration staging: {error}")))?;
        if file_names(&file)? != Some(1) {
            return Err(io::Error::other("invalid migration lease"));
        }
        let mut bytes = Vec::with_capacity(LEASE.len() + 1);
        (&mut file)
            .take(LEASE.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes != LEASE {
            if !LEASE.starts_with(&bytes) {
                return Err(io::Error::other("unrecognized migration lease"));
            }
            if holds_scratch(&path)? {
                return Err(unleased());
            }
            file.set_len(0)?;
            file.rewind()?;
            file.write_all(LEASE)?;
            preflight::during(|| {
                file.sync_all()?;
                sync_directory(&path)
            })?;
        }
        let directory = Self {
            path,
            identity,
            lease: same_file::Handle::from_file(file)?,
        };
        directory.require_owner()?;
        #[cfg(windows)]
        preflight::during(|| directory.restrict_access())?;
        Ok(directory)
    }

    fn require_owner(&self) -> io::Result<()> {
        let lock = self.path.join("lease");
        if !self.owns_path()?
            || !lock.symlink_metadata()?.is_file()
            || same_file::Handle::from_path(lock)? != self.lease
        {
            return Err(io::Error::other("migration lease was replaced"));
        }
        Ok(())
    }

    /// Remove inherited grants before trusting the directory, new or left
    /// by an earlier owner. The well-known OWNER RIGHTS SID applies to the
    /// directory and its children; the result is read back and refused if
    /// any other grant survives or another account owns it. Pin the
    /// directory against deletion while the system utility sets its ACL.
    ///
    /// Only a volume that stores no ACLs at all (FAT, exFAT) keeps the
    /// inherited ACL of the backup directory, which published backups
    /// always had. Anywhere else a refused, missing or stalled utility
    /// refuses the stage.
    #[cfg(windows)]
    fn restrict_access(&self) -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let pinned = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(0x0200_0000 | 0x0020_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
            .open(&self.path)?;
        let held = same_file::Handle::from_file(pinned)?;
        if held != self.identity || !self.owns_path()? {
            return Err(io::Error::other("migration staging directory was replaced"));
        }
        match access::harden(&self.path) {
            Ok(()) => access::verify(&self.path)?,
            Err(_) if access::lacks_persistent_acls(&self.path) => {}
            Err(error) => {
                return Err(io::Error::other(format!(
                    "cannot restrict migration staging to its owner: {error}"
                )))
            }
        }
        if !self.owns_path()? {
            return Err(io::Error::other("migration staging directory was replaced"));
        }
        Ok(())
    }

    fn owns_path(&self) -> io::Result<bool> {
        Ok(self.path.symlink_metadata()?.is_dir()
            && same_file::Handle::from_path(&self.path)? == self.identity)
    }

    /// Remove what an interrupted owner of this directory left: a second
    /// copy it never published, the copy and its pin, or either one alone,
    /// and then their SQLite sidecars. Anything else here, including
    /// sidecars without a copy or a name linked from elsewhere, is not ours
    /// to remove.
    fn reclaim(
        &self,
        copy: &Path,
        witness: &Path,
        published: &Published,
    ) -> Result<(), MigrationError> {
        let unpublished = self.path.join(UNPUBLISHED);
        if let Some(held) = single_scratch(&unpublished)? {
            self.unlink(&unpublished, &held, 1)?;
        }
        let judged = match (present(copy)?, present(witness)?) {
            // Sidecars without a copy are not ours, and no copy may claim them.
            (None, None) => {
                reject_sidecars(copy).map_err(|_| MigrationError::PathIdentityChanged)?;
                None
            }
            (Some(_), Some(_)) => {
                // One file under both names: the pair an owner pinned, and
                // at most the backup it published from them.
                let old = super::authority::recovery_file(copy)?;
                self.require_owner()?;
                if !old.regular_at(copy)? || !old.regular_at(witness)? {
                    return Err(MigrationError::PathIdentityChanged);
                }
                let links = match names(copy)? {
                    Some(2) => 2,
                    _ if published.links(copy, 3)? => 3,
                    _ => return Err(MigrationError::PathIdentityChanged),
                };
                Some((old, vec![copy, witness], links))
            }
            // A kill between creating the copy and pinning it, or between
            // removing one name and the other.
            (Some(_), None) => Some(lone(copy, published)?),
            (None, Some(_)) => Some(lone(witness, published)?),
        };
        // The sidecars go first: a kill here still leaves the copy that
        // claims them for the next owner.
        for suffix in SIDECARS {
            let sidecar = sidecar(copy, suffix);
            if let Some(held) = single_scratch(&sidecar)? {
                self.unlink(&sidecar, &held, 1)?;
            }
        }
        // Each name removed drops the file's count by one.
        if let Some((held, names, links)) = judged {
            for (name, links) in names.into_iter().zip((1..=links).rev()) {
                self.unlink(name, &held, links)?;
            }
        }
        preflight::during(|| sync_directory(&self.path))?;
        Ok(())
    }

    /// Unlink one name, checked immediately before: the directory
    /// and its lease are still ours, and the name still holds the file
    /// judged ours, with exactly the names it was judged to have. Checks
    /// made before a long removal never stand in for these.
    fn unlink(
        &self,
        name: &Path,
        held: &DatabaseFileHandle,
        links: u64,
    ) -> Result<(), MigrationError> {
        self.require_owner()?;
        if !held.regular_at(name)? || names(name)? != Some(links) {
            return Err(MigrationError::PathIdentityChanged);
        }
        preflight::during(|| fs::remove_file(name))?;
        Ok(())
    }
}

/// The file judged reclaimable, its names here, and how many names it has.
type Judged<'a> = (DatabaseFileHandle, Vec<&'a Path>, u64);

/// The regular file named only `name`, held open, or nothing there.
fn single_scratch(name: &Path) -> Result<Option<DatabaseFileHandle>, MigrationError> {
    if present(name)?.is_none() {
        return Ok(None);
    }
    if !single_link(name)? {
        return Err(MigrationError::PathIdentityChanged);
    }
    Ok(Some(super::authority::recovery_file(name)?))
}

fn unleased() -> io::Error {
    io::Error::other("migration staging holds files without a complete lease")
}

/// Whether the directory holds anything but its lease.
fn holds_scratch(path: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(path)? {
        if entry?.file_name() != "lease" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn lone<'a>(name: &'a Path, published: &Published) -> Result<Judged<'a>, MigrationError> {
    let links = if single_link(name)? {
        1
    } else if published.links(name, 2)? {
        2
    } else {
        return Err(MigrationError::PathIdentityChanged);
    };
    Ok((super::authority::recovery_file(name)?, vec![name], links))
}

#[cfg(test)]
thread_local! {
    /// Stands in for a volume without hard links.
    pub(super) static NO_HARD_LINKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn hard_link(original: &Path, link: &Path) -> io::Result<()> {
    #[cfg(test)]
    if NO_HARD_LINKS.get() {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    fs::hard_link(original, link)
}

fn private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn existing_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0020_0000);
    options.open(path)
}

/// Make a directory's entries durable where the platform can.
fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Rename `from` to `to` only while no file is named `to`, through the
/// locked `tempfile` crate's `persist_noclobber`, which never replaces a
/// file at `to`. It renames atomically without replacement where the system
/// can: `renameat2(RENAME_NOREPLACE)` on Linux, `renamex_np(RENAME_EXCL)` on
/// Apple systems and `MoveFileExW` without replacement on Windows. Where
/// that rename reports ENOSYS or EINVAL on Unix, it instead hard-links `to`,
/// which fails when `to` exists, then unlinks `from`; if only that unlink
/// fails, `from` keeps its name beside `to`. A stage reaches this only where
/// hard links already failed, so there that fallback fails too. On failure
/// `from` stays and `to` is untouched.
pub(super) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = tempfile::TempPath::try_from_path(from)?;
    source.disable_cleanup(true);
    source.persist_noclobber(to).map_err(|failed| failed.error)
}

/// The file now at `path`, held, when it is a regular file named only there
/// that holds exactly the verified bytes.
fn published_copy(
    path: &Path,
    bytes: u64,
    fingerprint: &grapt_types::DatabaseFingerprint,
) -> Result<DatabaseFileHandle, MigrationError> {
    let shown = super::authority::recovery_file(path)?;
    if file_names(shown.file())? != Some(1) {
        return Err(MigrationError::PathIdentityChanged);
    }
    if super::fingerprint(shown.file())? != (bytes, fingerprint.clone()) {
        return Err(MigrationError::BackupIntegrity(
            "published backup differs from the verified copy".into(),
        ));
    }
    Ok(shown)
}

/// The bytes an open file occupies on its volume.
fn allocation(file: &File) -> io::Result<u64> {
    Ok(occupied(&file.metadata()?))
}

/// Whether the volume holding `path` may give a file a new identity when a
/// rename lengthens its name: the FAT family, which Windows identifies the
/// same way it does a volume without ACLs. Unix file systems keep a held
/// file's inode, and NTFS and ReFS keep file IDs.
fn renumbers_on_rename(path: &Path) -> bool {
    #[cfg(windows)]
    return access::lacks_persistent_acls(path);
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// The volume cannot hard-link, as on FAT, exFAT and many FUSE and network
/// filesystems. Links stay the primary path wherever they work.
pub(super) fn link_unsupported(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Unsupported
            | io::ErrorKind::CrossesDevices
            | io::ErrorKind::PermissionDenied
    ) || error.raw_os_error().is_some_and(|code| {
        #[cfg(unix)]
        return [libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS].contains(&code);
        #[cfg(not(unix))]
        return code == 1; // ERROR_INVALID_FUNCTION
    })
}

pub(super) struct Stage {
    directory: Directory,
    path: PathBuf,
    witness: Option<PathBuf>,
    file: DatabaseFileHandle,
    published: Published,
    // A separate verified file published where hard links are unavailable,
    // and that file as reopened at its published name.
    copied: std::cell::OnceCell<DatabaseFileHandle>,
    shown: std::cell::OnceCell<Shown>,
    // The backup name a hard link gave the copy.
    linked: std::cell::OnceCell<PathBuf>,
}

/// A separate verified file as reopened at its published name.
struct Shown {
    handle: DatabaseFileHandle,
    /// Whether this run may remove it: only when the name still held the
    /// very file renamed there. On a volume that renumbers files on rename
    /// only its bytes were proven, and a byte-identical file put there by
    /// anyone else is never this run's to remove.
    removable: bool,
}

/// This database's scratch directory, owned and holding nothing an earlier
/// owner left, and the names of the copy and its pin there.
fn cleared(
    db: &Path,
    root: &Path,
    published: &Published,
) -> Result<(Directory, PathBuf, PathBuf), MigrationError> {
    let directory = Directory::acquire(stage_path(db, root)?)?;
    let path = directory.path.join("copy");
    let witness = directory.path.join("owned");
    directory.reclaim(&path, &witness, published)?;
    Ok((directory, path, witness))
}

/// Remove every copy of the database earlier migrations left under `root`:
/// published backups, and scratch an interrupted migration never cleared.
pub(super) fn discard(db: &Path, root: &Path) -> Result<(), MigrationError> {
    let name = db.file_name().ok_or(MigrationError::PathIdentityChanged)?;
    let published = Published::new(root, name);
    if present(&stage_path(db, root)?)?.is_some() {
        cleared(db, root, &published)?;
    }
    published.remove_all()?;
    Ok(())
}

impl Stage {
    pub(super) fn create(db: &Path, root: &Path) -> Result<Self, MigrationError> {
        fs::create_dir_all(root)?;
        let db_name = db
            .file_name()
            .ok_or(MigrationError::PathIdentityChanged)?
            .to_owned();
        let published = Published::new(root, &db_name);
        let (directory, path, witness) = cleared(db, root, &published)?;
        directory.require_owner()?;
        let file = DatabaseFileHandle::from_file(private_file(&path)?)?;
        let mut stage = Self {
            directory,
            path,
            witness: None,
            file,
            published,
            copied: std::cell::OnceCell::new(),
            shown: std::cell::OnceCell::new(),
            linked: std::cell::OnceCell::new(),
        };
        match hard_link(&stage.path, &witness) {
            Ok(()) => stage.witness = Some(witness),
            // The leased private directory alone marks the copy as ours.
            Err(error) if link_unsupported(&error) => {}
            Err(error) => return Err(error.into()),
        }
        stage.require_owned()?;
        preflight::during(|| sync_directory(&stage.directory.path))?;
        Ok(stage)
    }

    fn require_owned(&self) -> Result<(), MigrationError> {
        self.directory.require_owner()?;
        for name in std::iter::once(&self.path).chain(&self.witness) {
            if !self.file.regular_at(name)? {
                return Err(MigrationError::PathIdentityChanged);
            }
        }
        Ok(())
    }

    fn publication(&self) -> &DatabaseFileHandle {
        self.shown.get().map_or(&self.file, |shown| &shown.handle)
    }

    /// Bytes this stage holds on the backup volume: the copy, and the second
    /// file where hard links are unavailable. The published backup is one
    /// of them, so this is the room preflight budgeted, now in use.
    pub(super) fn allocated(&self) -> Result<u64, MigrationError> {
        let mut total = allocation(self.file.file())?;
        if let Some(copied) = self.copied.get() {
            total = total.saturating_add(allocation(copied.file())?);
        }
        Ok(total)
    }

    pub(super) fn require_published(&self, path: &Path) -> Result<(), MigrationError> {
        self.require_owned()?;
        if !self.publication().regular_at(path)? {
            return Err(MigrationError::PathIdentityChanged);
        }
        RecoveryEvidence::require_standalone(path)
    }

    /// Remove a backup this run published and will not use, through
    /// [`Directory::unlink`]: only while the name holds the file this run
    /// published, with exactly the names this run gave it. A name holding
    /// anything else, or a publication proven only by its bytes, is kept.
    fn discard(&self, path: &Path) -> Result<(), MigrationError> {
        self.require_owned()?;
        if present(path)?.is_none() || !self.publication().regular_at(path)? {
            return Ok(());
        }
        let links = match self.shown.get() {
            Some(shown) if shown.removable => 1,
            Some(_) => return Ok(()),
            // Hard-linked from the copy: this name, the copy and its pin.
            None => 2 + u64::from(self.witness.is_some()),
        };
        self.directory.unlink(path, self.publication(), links)
    }

    /// `primary`, after discarding the backup it leaves unused. A backup
    /// that could not be removed is reported with it, never dropped silently.
    pub(super) fn abandon(
        &self,
        backup: &BackupReceipt,
        primary: MigrationError,
    ) -> MigrationError {
        match self.discard(&backup.backup) {
            Ok(()) => primary,
            Err(error) => MigrationError::Backup(io::Error::other(format!(
                "{primary}; the unused backup {} was not removed: {error}",
                backup.backup.display()
            ))),
        }
    }

    pub(super) fn refuse_stale(&self, backup: &BackupReceipt) -> MigrationError {
        self.abandon(backup, MigrationError::SnapshotStale)
    }

    pub(super) fn snapshot(
        &self,
        src: &Connection,
        db: &Path,
        clock: &dyn ClockAuthority,
    ) -> Result<BackupReceipt, MigrationError> {
        self.require_owned()?;
        reject_sidecars(&self.path)?;
        let mut dst = self
            .file
            .open_sqlite(&self.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        // Scratch has no previous contents to roll back. Keep journals out
        // of the reclamation protocol, including on abrupt process death.
        dst.pragma_update(None, "journal_mode", "MEMORY")?;
        copy_pages(src, &mut dst)?;
        // SQLite can copy a WAL-mode header even onto an empty destination.
        // Return to rollback mode before read-only verification so opening
        // the verified image never needs private WAL or SHM sidecars. A kill
        // in this statement leaves sidecars that the next owner reclaims.
        dst.pragma_update(None, "journal_mode", "DELETE")?;
        drop(dst);
        self.require_owned()?;
        let (bytes, fingerprint) = super::verify_backup(&self.path, &self.file)?;
        self.require_owned()?;
        RecoveryEvidence::require_standalone(&self.path)?;
        preflight::during(|| self.file.file().sync_all())?;
        let stamp = clock.now().as_millis();
        for suffix in 0..=1024 {
            let candidate = self.published.name(stamp, suffix);
            let path = self.published.root.join(&candidate);
            reject_sidecars(&path)?;
            if !self.publish(&path, bytes, &fingerprint)? {
                continue;
            }
            self.require_published(&path)?;
            preflight::during(|| sync_directory(&self.published.root))?;
            return Ok(BackupReceipt {
                id: BackupId::new(candidate)
                    .ok_or_else(|| MigrationError::BackupIntegrity("empty backup id".into()))?,
                source: db.to_owned(),
                backup: path,
                bytes,
                fingerprint,
            });
        }
        Err(MigrationError::BackupDestinationExists(
            self.published.root.join(self.published.name(stamp, 0)),
        ))
    }

    /// Publish the verified copy at `path`, never replacing a file there.
    /// Returns false when the name is taken.
    fn publish(
        &self,
        path: &Path,
        bytes: u64,
        fingerprint: &grapt_types::DatabaseFingerprint,
    ) -> Result<bool, MigrationError> {
        match hard_link(&self.path, path) {
            Ok(()) => {
                let _first = self.linked.set(path.to_owned());
                return Ok(true);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(error) if link_unsupported(&error) => {}
            Err(error) => return Err(error.into()),
        }
        // No hard links here. A second file is written and verified under a
        // private name first, so no backup name ever holds unverified bytes.
        let target = match self.copied.get() {
            Some(target) => target,
            None => {
                let built = self.unpublished(bytes, fingerprint)?;
                self.copied.get_or_init(|| built)
            }
        };
        let unpublished = self.directory.path.join(UNPUBLISHED);
        self.require_owned()?;
        if !target.regular_at(&unpublished)? || names(&unpublished)? != Some(1) {
            return Err(MigrationError::PathIdentityChanged);
        }
        // The verified file takes the name only if no file holds it, in one
        // atomic step, so nothing at that name is ever replaced or removed.
        match preflight::during(|| rename_new(&unpublished, path)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        // Where file identities survive a rename, the name must still hold
        // the very file verified before it, which confirms publication and
        // lets this run remove it. FAT and exFAT can renumber a file the
        // rename lengthens, so there its length and digest alone confirm it,
        // and this run never removes it.
        let shown = published_copy(path, bytes, fingerprint).and_then(|handle| {
            let removable = handle == *target;
            if removable || renumbers_on_rename(path) {
                Ok(Shown { handle, removable })
            } else {
                Err(MigrationError::PathIdentityChanged)
            }
        });
        let shown = match shown {
            Ok(shown) if present(&unpublished)?.is_none() => shown,
            outcome => {
                let _removed = self.directory.unlink(path, target, 1);
                return Err(outcome.err().unwrap_or(MigrationError::PathIdentityChanged));
            }
        };
        self.require_owned()?;
        let _first = self.shown.set(shown);
        preflight::during(|| sync_directory(&self.directory.path))?;
        Ok(true)
    }

    /// Write the second file in the private directory and keep it only if it
    /// holds exactly the verified bytes. A kill here leaves only scratch.
    fn unpublished(
        &self,
        bytes: u64,
        fingerprint: &grapt_types::DatabaseFingerprint,
    ) -> Result<DatabaseFileHandle, MigrationError> {
        let path = self.directory.path.join(UNPUBLISHED);
        self.require_owned()?;
        let target = DatabaseFileHandle::from_file(private_file(&path)?)?;
        let written = (|| -> Result<(), MigrationError> {
            copy_file(self.file.file(), target.file())?;
            preflight::during(|| target.file().sync_all())?;
            if super::fingerprint(target.file())? != (bytes, fingerprint.clone()) {
                return Err(MigrationError::BackupIntegrity(
                    "published backup differs from the verified copy".into(),
                ));
            }
            self.require_owned()?;
            if !target.regular_at(&path)? || names(&path)? != Some(1) {
                return Err(MigrationError::PathIdentityChanged);
            }
            Ok(())
        })();
        if let Err(error) = written {
            let _removed = self.directory.unlink(&path, &target, 1);
            return Err(error);
        }
        Ok(target)
    }

    /// Remove this stage's scratch as reclamation does, each name through
    /// [`Directory::unlink`]. What it refuses stays for the next owner.
    fn release(&self) -> Result<(), MigrationError> {
        self.require_owned()?;
        // A verified second file that never took a published name.
        let unpublished = self.directory.path.join(UNPUBLISHED);
        if let Some(copied) = self.copied.get() {
            if matches!(copied.regular_at(&unpublished), Ok(true)) {
                self.directory.unlink(&unpublished, copied, 1)?;
            }
        }
        // Sidecars first, so a kill here leaves the copy that claims them.
        for suffix in SIDECARS {
            let sidecar = sidecar(&self.path, suffix);
            if let Some(held) = single_scratch(&sidecar)? {
                self.directory.unlink(&sidecar, &held, 1)?;
            }
        }
        // A backup hard-linked from the copy shares its file.
        let linked = self
            .linked
            .get()
            .is_some_and(|name| matches!(self.file.regular_at(name), Ok(true)));
        let names = std::iter::once(&self.path).chain(&self.witness);
        let mut links = 1 + u64::from(self.witness.is_some()) + u64::from(linked);
        for name in names {
            self.directory.unlink(name, &self.file, links)?;
            links -= 1;
        }
        preflight::during(|| sync_directory(&self.directory.path))?;
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _released = self.release();
    }
}

fn reject_sidecars(path: &Path) -> io::Result<()> {
    for suffix in SIDECARS {
        if present(&sidecar(path, suffix))?.is_some() {
            return Err(io::Error::other("unexpected migration backup sidecar"));
        }
    }
    Ok(())
}

fn copy_file(source: &File, target: &File) -> Result<(), MigrationError> {
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(source, &mut buf, total)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(source, &mut buf, total)?;
        if n == 0 {
            return Ok(());
        }
        let mut written = 0;
        while written < n {
            #[cfg(unix)]
            let w = std::os::unix::fs::FileExt::write_at(
                target,
                &buf[written..n],
                total + written as u64,
            )?;
            #[cfg(windows)]
            let w = std::os::windows::fs::FileExt::seek_write(
                target,
                &buf[written..n],
                total + written as u64,
            )?;
            if w == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero).into());
            }
            written += w;
        }
        total += n as u64;
        if total.is_multiple_of(4 * 1024 * 1024) {
            preflight::advanced();
        }
    }
}

fn copy_pages(src: &Connection, dst: &mut Connection) -> Result<(), MigrationError> {
    let backup = rusqlite::backup::Backup::new(src, dst)?;
    let mut copied = 0;
    loop {
        // Any step can block on I/O without reporting, and the last one
        // commits and syncs the whole copy. A busy wait between steps
        // reports nothing, so a source that never frees still stalls.
        let step = preflight::during(|| backup.step(PAGES_PER_STEP))?;
        match step {
            StepResult::Done => {
                preflight::advanced();
                return Ok(());
            }
            StepResult::More => {
                let pages = backup.progress();
                let completed = pages.pagecount - pages.remaining;
                if completed > copied {
                    copied = completed;
                    preflight::advanced();
                }
                std::thread::yield_now();
            }
            StepResult::Busy | StepResult::Locked => {
                std::thread::sleep(std::time::Duration::from_millis(5))
            }
            _ => {
                return Err(MigrationError::BackupIntegrity(
                    "unknown backup step".into(),
                ))
            }
        }
    }
}
