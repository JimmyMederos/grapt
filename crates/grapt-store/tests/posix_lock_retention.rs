//! Closing any descriptor for the database drops every POSIX lock this
//! process holds on it, SQLite's included. Every owned open hands over a store
//! whose connection still holds SQLite's lock, and readiness checks made while
//! the store is open leave it in place.
#![cfg(target_os = "linux")]

use grapt_store::{
    preflight_metadata_read_only, preflight_read_only, EventStore, OwnedEventStore,
    OwnedOpenAuthority, StoreReadiness,
};
use std::path::Path;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Whether this process holds a POSIX lock on the file `path` names. Each
/// descriptor's fdinfo lists the locks taken through it in one pass, and
/// reading it opens nothing on the file. `/proc/locks` is read a page at a
/// time, so locks taken or dropped elsewhere between pages can hide a lock
/// that is held throughout.
fn held(path: &Path) -> std::io::Result<bool> {
    let target = std::fs::canonicalize(path)?;
    for entry in std::fs::read_dir("/proc/self/fd")? {
        let entry = entry?;
        if !std::fs::read_link(entry.path()).is_ok_and(|link| link == target) {
            continue;
        }
        // A descriptor closed since the listing holds nothing now.
        let Ok(info) =
            std::fs::read_to_string(Path::new("/proc/self/fdinfo").join(entry.file_name()))
        else {
            continue;
        };
        if info
            .lines()
            .any(|line| line.starts_with("lock:") && line.contains(" POSIX "))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn open(path: &Path, authority: OwnedOpenAuthority) -> TestResult<OwnedEventStore> {
    Ok(EventStore::open_owned(path, "lock-retention", authority)?)
}

/// The open store keeps its lock through readiness checks and a pooled read.
fn assert_keeps_lock(path: &Path, owned: &OwnedEventStore, opened: &str) -> TestResult {
    assert!(
        held(path)?,
        "{opened} handed over a store without SQLite's lock"
    );
    assert!(matches!(preflight_read_only(path), StoreReadiness::Ready));
    assert!(matches!(
        preflight_metadata_read_only(path),
        StoreReadiness::Ready
    ));
    assert!(held(path)?, "a readiness check released SQLite's lock");
    let pool = owned
        .store()
        .read_pool()?
        .ok_or("a file store has readers")?;
    pool.checkout()?.finish()?;
    assert!(held(path)?, "a pooled read released SQLite's lock");
    Ok(())
}

#[test]
fn initialized_and_ready_opens_keep_sqlite_lock() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("database.sqlite3");
    let initialized = open(&path, OwnedOpenAuthority::Initialize)?;
    assert_keeps_lock(&path, &initialized, "initialization")?;
    drop(initialized);
    let ready = open(&path, OwnedOpenAuthority::OpenReady)?;
    assert_keeps_lock(&path, &ready, "a ready open")
}

#[test]
fn a_migrated_open_keeps_sqlite_lock() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("database.sqlite3");
    rusqlite::Connection::open(&path)?.execute_batch(
        "CREATE TABLE event_sequence (aggregate_id text PRIMARY KEY, seq integer NOT NULL, owner_id text);
        CREATE TABLE event (id text PRIMARY KEY, aggregate_id text NOT NULL, seq integer NOT NULL, created integer NOT NULL, type text NOT NULL, data text NOT NULL);",
    )?;
    let StoreReadiness::MigrationNeeded(plan) = preflight_read_only(&path) else {
        return Err("a legacy store needs migration".into());
    };
    let migrated = open(&path, OwnedOpenAuthority::Migrate(plan))?;
    assert_keeps_lock(&path, &migrated, "a migrated open")
}

/// A ready store at `path`, closed again: the file every later case opens.
fn initialized(path: &Path) -> TestResult {
    drop(open(path, OwnedOpenAuthority::Initialize)?);
    Ok(())
}

#[test]
fn a_refused_second_initialize_keeps_sqlite_lock() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("database.sqlite3");
    let store = open(&path, OwnedOpenAuthority::Initialize)?;
    assert!(open(&path, OwnedOpenAuthority::Initialize).is_err());
    assert!(held(&path)?, "a refused initialize released SQLite's lock");
    drop(store);
    Ok(())
}

#[test]
fn dropping_a_bound_database_keeps_its_store_lock() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("database.sqlite3");
    initialized(&path)?;
    let bound = grapt_store::BoundDatabaseFile::open(&path)?;
    let store = bound.open_store("lock-retention")?;
    drop(bound);
    assert!(
        held(&path)?,
        "dropping the binding released its store's lock"
    );
    drop(store);
    Ok(())
}

#[test]
fn dropping_the_writer_keeps_a_live_reader_lock() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("database.sqlite3");
    initialized(&path)?;
    let writer = open(&path, OwnedOpenAuthority::OpenReady)?;
    let pool = writer
        .store()
        .read_pool()?
        .ok_or("a file store has readers")?;
    let lease = pool.checkout()?;
    drop(writer);
    assert!(held(&path)?, "dropping the writer released a reader's lock");
    lease.finish()?;
    Ok(())
}

#[test]
fn two_stores_on_one_database_keep_each_other_locked() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("database.sqlite3");
    initialized(&path)?;
    let first = open(&path, OwnedOpenAuthority::OpenReady)?;
    let second = EventStore::open(&path, "lock-retention")?;
    drop(second);
    assert!(held(&path)?, "closing one store released the other's lock");
    let third = open(&path, OwnedOpenAuthority::OpenReady)?;
    drop(first);
    assert!(
        held(&path)?,
        "closing one owned store released the other's lock"
    );
    drop(third);
    Ok(())
}

/// How many of this process's descriptors are open on the file `path` names.
fn descriptors(path: &Path) -> TestResult<usize> {
    let target = std::fs::canonicalize(path)?;
    let mut count = 0;
    for entry in std::fs::read_dir("/proc/self/fd")? {
        if std::fs::read_link(entry?.path()).is_ok_and(|link| link == target) {
            count += 1;
        }
    }
    Ok(count)
}

#[test]
fn binding_a_held_path_opens_no_descriptor() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("database.sqlite3");
    let store = open(&path, OwnedOpenAuthority::Initialize)?;
    let before = descriptors(&path)?;
    for _ in 0..32 {
        drop(grapt_store::BoundDatabaseFile::open(&path)?);
    }
    assert_eq!(
        descriptors(&path)?,
        before,
        "binding a held path opened a descriptor"
    );
    assert!(held(&path)?, "binding a held path released SQLite's lock");
    drop(store);
    Ok(())
}

#[test]
fn concurrent_close_and_reopen_never_lose_the_lock() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("database.sqlite3");
    initialized(&path)?;
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let path = path.clone();
            std::thread::spawn(
                move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                    for round in 0..40 {
                        let store =
                            EventStore::open(&path, "lock-retention").map_err(|e| e.to_string())?;
                        if !held(&path).map_err(|e| e.to_string())? {
                            return Err(format!("round {round}: an open store held no lock").into());
                        }
                        drop(store);
                    }
                    Ok(())
                },
            )
        })
        .collect();
    for worker in workers {
        worker
            .join()
            .map_err(|_| "a worker panicked")?
            .map_err(|error| -> Box<dyn std::error::Error> { error })?;
    }
    Ok(())
}

#[test]
fn a_fifo_path_is_refused_without_blocking() -> TestResult {
    let root = tempfile::tempdir()?;
    let fifo = root.path().join("database.sqlite3");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status()?;
    assert!(made.success(), "mkfifo failed");
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(EventStore::open(&fifo, "lock-retention").is_err());
    });
    // An unrelated database opens meanwhile.
    initialized(&root.path().join("other.sqlite3"))?;
    let refused = receiver.recv_timeout(std::time::Duration::from_secs(10))?;
    assert!(refused, "a FIFO was opened as a database");
    Ok(())
}
