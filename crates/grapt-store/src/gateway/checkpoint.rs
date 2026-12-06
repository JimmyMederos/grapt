//! The WAL copy-back thread. The writer runs with `wal_autocheckpoint=0`, so
//! no commit pays for a checkpoint; this thread runs PASSIVE checkpoints on
//! its own connection after commits and on a slow tick. PASSIVE never waits
//! for readers or the writer: it copies what it can and tries again later.
//! A pass holds the checkpoint lock the writer takes for its WAL cut, so the
//! two never refuse each other as busy.
//!
//! Its connection runs only `wal_checkpoint`, so it carries no governed-write
//! denial; it is crate-private and never lent out.
use super::GatewayError;
use crate::read_pool::ReadPool;
use rusqlite::{Connection, OpenFlags};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// How long the thread sleeps without a nudge before it checks again.
const TICK: Duration = Duration::from_secs(1);

/// What the checkpoint thread has done, read from outside it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckpointStats {
    /// A checkpoint thread is running; a memory store has none.
    pub running: bool,
    /// Write jobs the writer finished since it started: grouped
    /// transactions and exclusive jobs.
    pub writes: u64,
    /// PASSIVE passes that copied the whole WAL back.
    pub complete: u64,
    /// Passes that copied only part of it, or found the database busy.
    pub partial: u64,
    /// Passes SQLite refused, and the latest refusal.
    pub failures: u64,
    pub last_error: Option<String>,
    /// TRUNCATE cuts the writer ran because the WAL passed its cap, and
    /// how many of them a reader held back.
    pub cuts: u64,
    pub cuts_held: u64,
    /// Jobs refused because the WAL stayed past its cap.
    pub stalled: u64,
}

#[derive(Debug, Default)]
pub(super) struct State {
    running: AtomicBool,
    commits: AtomicU64,
    copied: AtomicU64,
    complete: AtomicU64,
    partial: AtomicU64,
    failures: AtomicU64,
    stop: AtomicBool,
    last_error: Mutex<Option<String>>,
    cuts: AtomicU64,
    cuts_held: AtomicU64,
    stalled: AtomicU64,
    /// Held by one checkpoint at a time: a PASSIVE pass or the writer's cut.
    pass: Mutex<()>,
}

impl State {
    pub(super) fn stats(&self) -> CheckpointStats {
        CheckpointStats {
            running: self.running.load(Ordering::Acquire),
            writes: self.commits.load(Ordering::Acquire),
            complete: self.complete.load(Ordering::Acquire),
            partial: self.partial.load(Ordering::Acquire),
            failures: self.failures.load(Ordering::Acquire),
            // A poisoned record is reported as such, never as "no error".
            last_error: match self.last_error.lock() {
                Ok(last) => last.clone(),
                Err(_) => Some("the checkpoint error record is poisoned".into()),
            },
            cuts: self.cuts.load(Ordering::Acquire),
            cuts_held: self.cuts_held.load(Ordering::Acquire),
            stalled: self.stalled.load(Ordering::Acquire),
        }
    }

    /// The checkpoint lock, for one checkpoint at a time on this database.
    /// `None` once a checkpoint panicked under it: whether that checkpoint
    /// finished is unknown, so no further pass or cut may assume it did.
    pub(super) fn pass(&self) -> Option<MutexGuard<'_, ()>> {
        self.pass.lock().ok()
    }

    /// The writer cut the WAL; `held` when a reader kept it from resetting.
    pub(super) fn cut(&self, held: bool) {
        self.cuts.fetch_add(1, Ordering::AcqRel);
        if held {
            self.cuts_held.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// The writer refused a job because the WAL stayed past its cap.
    pub(super) fn stall(&self) {
        self.stalled.fetch_add(1, Ordering::AcqRel);
    }

    fn fail(&self, error: &rusqlite::Error) {
        self.failures.fetch_add(1, Ordering::AcqRel);
        // A poisoned record already reports itself in `stats`.
        if let Ok(mut last) = self.last_error.lock() {
            *last = Some(error.to_string());
        }
    }
}

/// Stops and joins the thread when dropped.
#[derive(Debug)]
pub(super) struct Worker {
    state: Arc<State>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Start a thread for the writer's database file. A memory database has
    /// no WAL to copy back, so it gets an idle worker. The connection must
    /// reach the file the readers were bound to; a replaced path refuses.
    pub(super) fn start(
        writer: &Connection,
        readers: Option<&ReadPool>,
        state: Arc<State>,
    ) -> Result<Self, GatewayError> {
        let start = |error: &dyn std::fmt::Display| GatewayError::Start(error.to_string());
        let file: String = writer
            .query_row(
                "SELECT file FROM pragma_database_list WHERE name = 'main'",
                [],
                |row| row.get(0),
            )
            .map_err(|error| start(&error))?;
        if file.is_empty() {
            return Ok(Self {
                state,
                thread: None,
            });
        }
        let readers = readers.ok_or_else(|| {
            GatewayError::Start("a file database has no reader identity to bind to".into())
        })?;
        let connection = connect(readers).map_err(|error| start(&error))?;
        state.running.store(true, Ordering::Release);
        let shared = Arc::clone(&state);
        let thread = thread::Builder::new()
            .name("grapt-store-checkpoint".into())
            .spawn(move || copy(&connection, &shared));
        match thread {
            Ok(thread) => Ok(Self {
                state,
                thread: Some(thread),
            }),
            Err(error) => {
                state.running.store(false, Ordering::Release);
                Err(start(&error))
            }
        }
    }

    /// The writer committed; the WAL has grown.
    pub(super) fn nudge(&self) {
        self.state.commits.fetch_add(1, Ordering::AcqRel);
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
        self.state.running.store(false, Ordering::Release);
    }
}

/// Open the checkpoint connection through the readers' retained file
/// handle, so it is bound to the same file they are, not to whatever the
/// path names now.
fn connect(readers: &ReadPool) -> Result<Connection, Box<dyn std::error::Error>> {
    let connection = readers.open_bound(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    connection.busy_timeout(Duration::ZERO)?;
    connection.pragma_update(None, "wal_autocheckpoint", 0)?;
    Ok(connection)
}

fn copy(connection: &Connection, state: &State) {
    while !state.stop.load(Ordering::Acquire) {
        let commits = state.commits.load(Ordering::Acquire);
        if state.copied.load(Ordering::Acquire) != commits {
            let Some(pass) = state.pass() else {
                // The writer's next cut sees the same poison and stops.
                state.running.store(false, Ordering::Release);
                break;
            };
            let copied = passive(connection);
            drop(pass);
            match copied {
                Ok(true) => {
                    state.copied.store(commits, Ordering::Release);
                    state.complete.fetch_add(1, Ordering::AcqRel);
                }
                Ok(false) => {
                    state.partial.fetch_add(1, Ordering::AcqRel);
                }
                Err(error) => state.fail(&error),
            }
        }
        thread::park_timeout(TICK);
    }
}

/// One PASSIVE pass. True when every WAL frame was copied back; busy or a
/// partial copy is false, and the next pass tries again.
fn passive(connection: &Connection) -> rusqlite::Result<bool> {
    let row = connection.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    });
    match row {
        Ok((busy, log, copied)) => Ok(busy == 0 && log >= 0 && log == copied),
        Err(error)
            if matches!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}
