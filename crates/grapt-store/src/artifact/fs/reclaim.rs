//! Deleting the artifacts a deleted Session was the last to name.
//!
//! Content addressing shares one file between every Session that captured the
//! same bytes, and a capture is published before the event naming it commits,
//! sometimes long before. So "no stored row names it" does not prove an
//! artifact is unused. Work that may still commit such an event holds a lease
//! ([`FilesystemArtifactStore::for_session`]) on everything it captures, and a
//! file is deleted only once every lease on it belongs to an erased Session or
//! ended a while ago. A file nobody leased is kept until its capture is old.
//!
//! Files are deleted after the deletion commits, so a deletion that rolls back
//! loses nothing. What it still owes is recorded first, by [`owe`], and the
//! record goes only when the work is done, in this process or a later one.
//!
//! [`owe`]: FilesystemArtifactStore::owe
use super::{commit, open_regular, Backend, Filesystem, FilesystemArtifactStore, ObjectName};
use crate::artifact::digest::digest_of;
use crate::artifact::Sensitivity;
use crate::purge::{visit_digests, NamedDigests};
use grapt_types::{ArtifactId, ClockAuthority, SessionId, Timestamp};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, BufRead as _, ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

/// How long after a capture, or after the lease on it ended, an event naming
/// it may still be on its way to the writer.
const UNNAMED_MS: u64 = 30_000;

/// What this process captured lately, by store root. A capture registers here
/// before it looks for its file, and a reclaim holds this while it deletes, so
/// it never deletes a file a capture has just decided to reuse.
static CAPTURES: Mutex<BTreeMap<PathBuf, Captures>> = Mutex::new(BTreeMap::new());

#[derive(Default)]
struct Captures {
    issued: u64,
    leases: BTreeMap<u64, Held>,
    /// Captures no lease covers, and when each was made.
    loose: BTreeMap<String, i64>,
}

struct Held {
    session: String,
    ended: Option<i64>,
    names: BTreeSet<String>,
}

fn recent(then: i64, now: i64) -> bool {
    now.abs_diff(then) < UNNAMED_MS
}

fn captures() -> io::Result<MutexGuard<'static, BTreeMap<PathBuf, Captures>>> {
    // A panic part way may have left a lease unrecorded, so nothing here can
    // be trusted to say a file is free.
    CAPTURES
        .lock()
        .map_err(|_| io::Error::other("the record of artifact captures is unreadable; restart"))
}

impl Captures {
    /// Whether work outside the `erased` Sessions may still name `digest`.
    fn holds(&self, digest: &str, erased: &HashSet<String>, now: i64) -> bool {
        self.loose.get(digest).is_some_and(|at| recent(*at, now))
            || self.leases.values().any(|held| {
                held.names.contains(digest)
                    && !erased.contains(&held.session)
                    && held.ended.is_none_or(|at| recent(at, now))
            })
    }

    fn knows(&self, digest: &str) -> bool {
        self.leases.values().any(|held| held.names.contains(digest))
    }

    fn expire(&mut self, now: i64) {
        self.loose.retain(|_, at| recent(*at, now));
        self.leases
            .retain(|_, held| held.ended.is_none_or(|at| recent(at, now)));
    }
}

/// One Session's hold on what it captures, until the work that captured it is
/// dropped.
pub(super) struct Lease {
    root: PathBuf,
    id: u64,
    clock: Arc<dyn ClockAuthority + Send + Sync>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let now = self.clock.now().as_millis();
        let Ok(mut captures) = captures() else {
            return;
        };
        if let Some(store) = captures.get_mut(&self.root) {
            if let Some(held) = store.leases.get_mut(&self.id) {
                held.ended = Some(now);
            }
            store.expire(now);
        }
    }
}

/// Work a deletion recorded before it committed. Whether it did commit is for
/// the rows to say; see [`crate::EventStore::is_purged`].
#[derive(Debug)]
pub struct Owed {
    record: PathBuf,
    /// The Session being deleted; `None` when the record does not read, so
    /// nothing may be deleted on its word.
    pub session: Option<SessionId>,
    /// The artifacts to delete if nothing names them; `None` when the database
    /// file is to be rewritten.
    pub files: Option<NamedDigests>,
}

/// The longest line a record may have: its first, a Session id.
const MAX_LINE: u64 = 64 * 1_024;

fn owed_name(session: &SessionId) -> String {
    digest_of(session.as_str().as_bytes(), Sensitivity::Ordinary, &[])
}

/// What a record says: the Session it is named for, then one digest a line.
/// `None` for anything else.
fn stated(record: &Path) -> io::Result<Option<(SessionId, NamedDigests)>> {
    let mut lines = io::BufReader::new(std::fs::File::open(record)?);
    let mut session = None;
    let mut digests = NamedDigests::new();
    loop {
        let mut line = Vec::new();
        if lines.by_ref().take(MAX_LINE).read_until(b'\n', &mut line)? == 0 {
            return Ok(session.map(|session| (session, digests)));
        }
        let line = line
            .strip_suffix(b"\n")
            .and_then(|line| std::str::from_utf8(line).ok());
        let Some(line) = line else {
            return Ok(None);
        };
        if session.is_some() {
            if !ArtifactId::new(line).is_some_and(|id| ObjectName::of(&id).is_some()) {
                return Ok(None);
            }
            digests.insert(line.to_owned());
        } else {
            let named = record.file_stem().and_then(std::ffi::OsStr::to_str);
            session = line.parse().ok();
            if session.as_ref().map(owed_name).as_deref() != named {
                return Ok(None);
            }
        }
    }
}

/// Record that a capture published or reused this record at `now`.
pub(super) fn stamp(record: &std::fs::File, now: Timestamp) -> io::Result<()> {
    let since_epoch = Duration::from_millis(u64::try_from(now.as_millis()).unwrap_or(0));
    record.set_modified(SystemTime::UNIX_EPOCH + since_epoch)
}

fn stamped_ms(record: &Path) -> io::Result<Option<i64>> {
    let modified = match std::fs::symlink_metadata(record) {
        Ok(status) => status.modified()?,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let since_epoch = modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since_epoch.as_millis())
        .map(Some)
        .map_err(io::Error::other)
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        Ok(()) | Err(_) => Ok(()),
    }
}

impl FilesystemArtifactStore {
    /// This store for one Session's work. Everything captured through it, or
    /// through a clone of it, stays until the last clone is dropped. If the
    /// record of captures is unreadable, every capture is refused instead.
    pub fn for_session(&self, session: &SessionId) -> Self {
        let mut store = self.shared_clone();
        if let (Backend::Filesystem(disk), Ok(mut captures)) = (&self.backend, captures()) {
            let held = captures.entry(disk.root.clone()).or_default();
            held.issued += 1;
            let id = held.issued;
            held.leases.insert(
                id,
                Held {
                    session: session.as_str().to_owned(),
                    ended: None,
                    names: BTreeSet::new(),
                },
            );
            store.lease = Some(Arc::new(Lease {
                root: disk.root.clone(),
                id,
                clock: Arc::clone(&self.clock),
            }));
        }
        store
    }

    /// Announce a capture of `name` before its files are looked for.
    pub(super) fn capturing(&self, disk: &Filesystem, name: ObjectName<'_>) -> io::Result<()> {
        let mut captures = captures()?;
        let store = captures.entry(disk.root.clone()).or_default();
        let lease = self.lease.as_ref().map(|lease| lease.id);
        if let Some(held) = lease.and_then(|id| store.leases.get_mut(&id)) {
            held.names.insert(name.0.to_owned());
        } else {
            let now = self.clock.now().as_millis();
            store.expire(now);
            store.loose.insert(name.0.to_owned(), now);
        }
        Ok(())
    }

    /// The digests a stored JSON object names: an undo manifest's file states
    /// or a tool result's attachments. Any other artifact names nothing, nor
    /// does one this store does not hold.
    pub fn named_within(&self, digest: &str) -> io::Result<NamedDigests> {
        let mut named = NamedDigests::new();
        let id = ArtifactId::new(digest);
        let (Backend::Filesystem(disk), Some(name)) =
            (&self.backend, id.as_ref().and_then(ObjectName::of))
        else {
            return Ok(named);
        };
        let file = match open_regular(&disk.object_path(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(named),
            Err(error) => return Err(error),
        };
        let mut reader = io::BufReader::new(file);
        if reader.fill_buf()?.first() == Some(&b'{') {
            let mut contents = Vec::new();
            reader.read_to_end(&mut contents)?;
            visit_digests(&contents, |digest| {
                named.insert(digest.to_owned());
            });
        }
        Ok(named)
    }

    /// Delete the artifacts among `digests`, which no stored row names, and
    /// return those that work outside the `erased` Sessions may still name.
    /// Call it on the thread that commits events, after reading the rows: a
    /// commit in between could name one. A record goes before its object, and
    /// a failure part way can be repeated.
    pub fn reclaim(
        &self,
        digests: &NamedDigests,
        erased: &HashSet<String>,
    ) -> io::Result<NamedDigests> {
        let mut kept = NamedDigests::new();
        let Backend::Filesystem(disk) = &self.backend else {
            return Ok(kept);
        };
        let mut captures = captures()?;
        let store = captures.entry(disk.root.clone()).or_default();
        let now = self.clock.now().as_millis();
        let (mut records, mut objects) = (Vec::new(), Vec::new());
        for id in digests.iter().filter_map(ArtifactId::new) {
            let Some(name) = ObjectName::of(&id) else {
                continue;
            };
            let record = disk.meta_path(name);
            // Without a lease to explain it, a fresh file may be another
            // process's, or this one's from before a restart.
            let unexplained = !store.knows(name.0)
                && stamped_ms(&record)?.is_some_and(|stamped| recent(stamped, now));
            if unexplained || store.holds(name.0, erased, now) {
                kept.insert(name.0.to_owned());
                continue;
            }
            records.push(record);
            objects.push(disk.object_path(name));
        }
        let mut parents = BTreeSet::new();
        for path in records.iter().chain(&objects) {
            remove(path)?;
            parents.extend(path.parent());
        }
        for parent in parents.into_iter().filter(|parent| parent.is_dir()) {
            commit::sync_directory(parent)?;
        }
        Ok(kept)
    }

    /// Record, durably and before `session`'s deletion commits, that its
    /// `files` are to be deleted and the database file rewritten. A record
    /// whose deletion never committed costs only the check that finds so.
    pub fn owe(&self, session: &SessionId, files: &NamedDigests) -> io::Result<()> {
        let Backend::Filesystem(disk) = &self.backend else {
            return Ok(());
        };
        let owed = disk.root.join("owed");
        std::fs::create_dir_all(&owed)?;
        let name = owed_name(session);
        let mut digests: Vec<&str> = files.iter().map(String::as_str).collect();
        digests.sort_unstable();
        for (kind, digests) in [("files", digests), ("rows", Vec::new())] {
            let mut contents = [&[session.as_str()], &digests[..]].concat().join("\n");
            contents.push('\n');
            let mut temporary = disk.temporary()?;
            let file = temporary.file()?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            drop(temporary.file.take());
            if let Some(path) = &temporary.path {
                std::fs::rename(path, owed.join(format!("{name}.{kind}")))?;
            }
            temporary.path = None;
        }
        commit::sync_directory(&owed)?;
        commit::sync_directory(&disk.root)
    }

    /// Everything deletions still owe, those of an earlier process included.
    pub fn owed(&self) -> io::Result<Vec<Owed>> {
        let mut owed = Vec::new();
        let Backend::Filesystem(disk) = &self.backend else {
            return Ok(owed);
        };
        let entries = match std::fs::read_dir(disk.root.join("owed")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(owed),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let record = entry?.path();
            let kind = record.extension().and_then(std::ffi::OsStr::to_str);
            let files = match kind {
                Some("files") => true,
                Some("rows") => false,
                _ => continue,
            };
            let (session, digests) = stated(&record)?.unzip();
            owed.push(Owed {
                record,
                session,
                files: files.then(|| digests.unwrap_or_default()),
            });
        }
        Ok(owed)
    }

    /// Keep a record that does not read out of [`Self::owed`], for a person to
    /// look at.
    pub fn set_aside(&self, owed: &Owed) -> io::Result<()> {
        let mut damaged = owed.record.clone().into_os_string();
        damaged.push(".damaged");
        std::fs::rename(&owed.record, damaged)
    }

    /// Forget work that is done.
    pub fn settle(&self, owed: &Owed) -> io::Result<()> {
        remove(&owed.record)
    }
}
