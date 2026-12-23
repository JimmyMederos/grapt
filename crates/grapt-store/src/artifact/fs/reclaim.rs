//! Deleting the artifacts a deleted Session was the last to name.
//!
//! Content addressing shares one file between every Session that captured the
//! same bytes, and a capture is published before the event naming it commits.
//! So "no stored row names it" does not prove an artifact is unused: another
//! Session may have captured it a moment ago. Each capture therefore stamps
//! the record it publishes or reuses, and a reclaim refuses a record stamped
//! recently by someone other than the Session being deleted.
use super::{commit, open_regular, Backend, FilesystemArtifactStore, ObjectName};
use crate::purge::{visit_digests, NamedDigests};
use grapt_types::{ArtifactId, Timestamp};
use std::io::{self, BufRead as _, ErrorKind, Read as _};
use std::path::PathBuf;
use std::sync::{RwLock, RwLockReadGuard};
use std::time::{Duration, SystemTime};

/// How long a capture may still be waiting for the event that names it.
const UNNAMED_MS: u64 = 30_000;

/// Captures publish and check under a shared hold; a reclaim checks and
/// deletes under an exclusive one, so it never deletes a file a capture has
/// just decided to reuse. A reclaim that panicked may have deleted only part of
/// an artifact, so after one every later capture and reclaim is refused.
static PUBLICATION: RwLock<()> = RwLock::new(());

#[derive(Debug, thiserror::Error)]
pub enum ReclaimError {
    #[error("artifact file: {0}")]
    File(#[from] io::Error),
    /// Another Session captured the same bytes and has not recorded them yet.
    #[error("another session is saving identical output; try again in a few seconds")]
    InUse,
}

pub(super) fn publishing() -> io::Result<RwLockReadGuard<'static, ()>> {
    PUBLICATION.read().map_err(|_| interrupted())
}

fn interrupted() -> io::Error {
    io::Error::other("an artifact deletion was interrupted; restart to use the store again")
}

/// Record that a capture published or reused this record at `now`.
pub(super) fn stamp(record: &std::fs::File, now: Timestamp) -> io::Result<()> {
    let since_epoch = Duration::from_millis(u64::try_from(now.as_millis()).unwrap_or(0));
    record.set_modified(SystemTime::UNIX_EPOCH + since_epoch)
}

fn stamped_ms(record: &std::fs::Metadata) -> io::Result<i64> {
    let since_epoch = record
        .modified()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since_epoch.as_millis()).map_err(io::Error::other)
}

impl FilesystemArtifactStore {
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

    /// Delete the artifacts among `digests`, which no stored row names, for a
    /// Session whose last event was at `last_event`. Either every file is
    /// checked and then deleted, or [`ReclaimError::InUse`] deletes none. A
    /// failure part way can be repeated. A memory store holds nothing on disk
    /// and keeps its artifacts until it is dropped.
    pub fn reclaim<'a>(
        &self,
        digests: impl IntoIterator<Item = &'a String>,
        last_event: Timestamp,
    ) -> Result<(), ReclaimError> {
        let Backend::Filesystem(disk) = &self.backend else {
            return Ok(());
        };
        let _exclusive = PUBLICATION.write().map_err(|_| interrupted())?;
        let now = self.clock.now().as_millis();
        let mut held: Vec<PathBuf> = Vec::new();
        for id in digests.into_iter().filter_map(ArtifactId::new) {
            let Some(name) = ObjectName::of(&id) else {
                continue;
            };
            let record = disk.meta_path(name);
            match std::fs::symlink_metadata(&record) {
                Ok(status) => {
                    let stamped = stamped_ms(&status)?;
                    if stamped > last_event.as_millis() && now.abs_diff(stamped) < UNNAMED_MS {
                        return Err(ReclaimError::InUse);
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            held.extend([disk.object_path(name), record]);
        }
        for path in held {
            match std::fs::remove_file(&path) {
                Ok(()) => commit::sync_parents(&path, commit::sync_directory)?,
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}
