//! One open descriptor per database file in this process.
//!
//! On Unix, closing any descriptor for a file drops every POSIX lock this
//! process holds on it, SQLite's included. So every handle this process keeps
//! on a database file shares one generation of descriptors, found by device
//! and inode, and that generation closes only once the last handle is gone. A
//! descriptor handed in for a file that is already held stays open beside the
//! shared one and closes with it, never before. A new generation for the same
//! file starts only after the previous one has closed, so its connections
//! never take locks that a late close would then drop.
//!
//! The process-wide map is touched only in memory; every `stat` and `open`
//! runs outside it, and an `open` runs under the one file's slot, so a slow
//! or blocking path never stalls an unrelated database. Windows locks belong
//! to handles, so each handle there keeps its own.
//!
//! A poisoned lock here fails every open that needs it. Recovering one would
//! trust a generation map a panic left half-written, and a wrong map closes a
//! descriptor under SQLite's locks, so the process refuses instead.
use super::DatabaseFileIdentity;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::Arc;

#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, Weak};

/// The descriptors every handle on one database file shares.
#[derive(Debug)]
pub(super) struct Generation {
    pub(super) identity: DatabaseFileIdentity,
    // A new store is linked under its final name after SQLite closes.
    // Keep both descriptors until the generation closes so switching the
    // VFS to the published name never drops another connection's locks.
    #[cfg(unix)]
    pub(super) published: std::sync::OnceLock<DatabaseFileIdentity>,
    /// Later descriptors for the same file, closed only with this one.
    #[cfg(unix)]
    spares: Mutex<Vec<File>>,
    /// Declared last, so it drops after every descriptor above has closed.
    #[cfg(unix)]
    _closed: Closed,
}

/// The state of one file's generations.
#[cfg(unix)]
#[derive(Debug, Default)]
struct Slot {
    state: Mutex<SlotState>,
    closed: Condvar,
}

#[cfg(unix)]
#[derive(Debug, Default)]
struct SlotState {
    live: Weak<Generation>,
    /// A generation has started and its descriptors have not all closed.
    open: bool,
}

/// Marks its generation closed once every descriptor in it has closed.
#[cfg(unix)]
#[derive(Debug)]
struct Closed(Arc<Slot>);

#[cfg(unix)]
impl Drop for Closed {
    fn drop(&mut self) {
        // A poisoned slot refuses every later open, so the flag it can no
        // longer clear is never read; waiters still wake and refuse.
        if let Ok(mut state) = self.0.state.lock() {
            state.open = false;
        }
        self.0.closed.notify_all();
    }
}

#[cfg(unix)]
fn poisoned() -> std::io::Error {
    std::io::Error::other(
        "the database file registry is poisoned by an earlier panic; restart the process",
    )
}

/// Refuse without closing `file`. A poisoned registry cannot say whether
/// this process already holds the file, and closing any descriptor for a
/// held file drops every POSIX lock SQLite has on it. Leaking one descriptor
/// on a path that already refuses every later open is the safe cost.
#[cfg(unix)]
fn park(file: File, error: std::io::Error) -> std::io::Error {
    std::mem::forget(file);
    error
}

#[cfg(unix)]
impl Slot {
    fn lock(&self) -> std::io::Result<MutexGuard<'_, SlotState>> {
        self.state.lock().map_err(|_| poisoned())
    }

    /// The live generation, after waiting out one that is still closing.
    fn settle<'a>(
        &'a self,
        mut state: MutexGuard<'a, SlotState>,
    ) -> std::io::Result<(MutexGuard<'a, SlotState>, Option<Arc<Generation>>)> {
        loop {
            if let Some(live) = state.live.upgrade() {
                return Ok((state, Some(live)));
            }
            if !state.open {
                return Ok((state, None));
            }
            state = self.closed.wait(state).map_err(|_| poisoned())?;
        }
    }

    /// Start a generation around `file`; the previous one has closed.
    fn start(
        self: &Arc<Self>,
        state: &mut SlotState,
        file: File,
    ) -> std::io::Result<Arc<Generation>> {
        let generation = Arc::new(Generation {
            identity: DatabaseFileIdentity(same_file::Handle::from_file(file)?),
            published: std::sync::OnceLock::new(),
            spares: Mutex::new(Vec::new()),
            _closed: Closed(Arc::clone(self)),
        });
        state.live = Arc::downgrade(&generation);
        state.open = true;
        Ok(generation)
    }
}

/// Each held file's slot, by device and inode.
#[cfg(unix)]
type Registry = HashMap<(u64, u64), Weak<Slot>>;

#[cfg(unix)]
static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The slot for one file. In memory only: no filesystem call runs under the
/// process-wide lock.
#[cfg(unix)]
fn slot(key: (u64, u64)) -> std::io::Result<Arc<Slot>> {
    let mut registry = REGISTRY.lock().map_err(|_| poisoned())?;
    registry.retain(|_, slot| slot.strong_count() > 0);
    if let Some(slot) = registry.get(&key).and_then(Weak::upgrade) {
        return Ok(slot);
    }
    let slot = Arc::new(Slot::default());
    registry.insert(key, Arc::downgrade(&slot));
    Ok(slot)
}

/// The device and inode of a regular file; anything else is refused before
/// it is opened, so a FIFO or device never blocks an open.
#[cfg(unix)]
fn regular_key(metadata: &std::fs::Metadata) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    if !metadata.is_file() {
        return Err(not_a_file());
    }
    Ok((metadata.dev(), metadata.ino()))
}

fn not_a_file() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "database path is not a file",
    )
}

/// Retain `file`: the generation already held for its file when there is
/// one, keeping `file` open beside it, else a new one around `file`.
pub(super) fn adopt(file: File) -> std::io::Result<Arc<Generation>> {
    #[cfg(unix)]
    {
        let key = regular_key(&file.metadata()?)?;
        let slot = match slot(key) {
            Ok(slot) => slot,
            Err(error) => return Err(park(file, error)),
        };
        let state = match slot.lock() {
            Ok(state) => state,
            Err(error) => return Err(park(file, error)),
        };
        let (mut state, live) = match slot.settle(state) {
            Ok(settled) => settled,
            Err(error) => return Err(park(file, error)),
        };
        if let Some(live) = live {
            match live.spares.lock() {
                Ok(mut spares) => spares.push(file),
                Err(_) => return Err(park(file, poisoned())),
            }
            return Ok(live);
        }
        slot.start(&mut state, file)
    }
    #[cfg(not(unix))]
    {
        if !file.metadata()?.is_file() {
            return Err(not_a_file());
        }
        Ok(Arc::new(Generation {
            identity: DatabaseFileIdentity(same_file::Handle::from_file(file)?),
        }))
    }
}

/// The generation held for the file `path` names, opened with `options` only
/// when none is held. A held generation is reused without opening the path,
/// so nothing is opened or closed on a file this process holds; the path is
/// resolved by `stat`, following links as an open would.
pub(super) fn open(path: &Path, options: &OpenOptions) -> std::io::Result<Arc<Generation>> {
    #[cfg(unix)]
    {
        let key = regular_key(&std::fs::metadata(path)?)?;
        let slot = slot(key)?;
        let (mut state, live) = slot.settle(slot.lock()?)?;
        if let Some(live) = live {
            return Ok(live);
        }
        let file = options.open(path)?;
        if regular_key(&file.metadata()?)? != key {
            // The path now names another file: hold it under that file's slot.
            drop(state);
            return adopt(file);
        }
        slot.start(&mut state, file)
    }
    #[cfg(not(unix))]
    {
        adopt(options.open(path)?)
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_poisoned_mid_update_refuses_instead_of_trusting_its_map() {
        let slot = Arc::new(Slot::default());
        let poisoner = Arc::clone(&slot);
        let panicked = std::thread::spawn(move || {
            let _held = poisoner.state.lock();
            panic!("a generation update panicked under the slot lock");
        })
        .join();
        assert!(panicked.is_err());
        assert!(slot.lock().is_err(), "a poisoned slot must refuse");
        // Its generation's close still wakes waiters instead of panicking.
        drop(Closed(Arc::clone(&slot)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_adoption_keeps_the_descriptor_open() -> std::io::Result<()> {
        use std::os::fd::AsRawFd as _;
        let held = tempfile::NamedTempFile::new()?;
        let (file, path) = (File::open(held.path())?, held.path().canonicalize()?);
        let poisoner = slot(regular_key(&file.metadata()?)?)?;
        let _slot = Arc::clone(&poisoner);
        let _ = std::thread::spawn(move || {
            let _held = poisoner.state.lock();
            panic!("poison the held file's slot");
        })
        .join();
        let fd = file.as_raw_fd();
        assert!(adopt(file).is_err(), "a poisoned slot must refuse");
        // Closing it would drop every POSIX lock this process holds there.
        let target = std::fs::read_link(format!("/proc/self/fd/{fd}"))?;
        assert_eq!(target, path);
        Ok(())
    }
}
