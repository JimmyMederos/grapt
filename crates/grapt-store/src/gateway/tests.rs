//! A rollback that fails stops the writer. SQLite will not fail a ROLLBACK
//! on demand, so this injects the failure at the one place the writer rolls
//! back.
use super::{GatewayConfig, GatewayError, StoreGateway, WriteFailure};
use crate::{EventStore, OsRandomIds};
use grapt_types::IdAuthority;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(super) static ROLLBACK_FAILS: AtomicBool = AtomicBool::new(false);

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn deferred_foreign_key_commit_refusal_keeps_the_sqlite_cause() -> TestResult {
    use std::error::Error;

    let store = EventStore::open_in_memory()?;
    store.connection().execute_batch(
        "CREATE TABLE parent (id INTEGER PRIMARY KEY);
         CREATE TABLE child (parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);",
    )?;
    let owner = StoreGateway::start(store, GatewayConfig::default())?;
    let error = owner
        .handle()
        .write_full(|tx| {
            tx.execute("INSERT INTO parent VALUES (1)", [])?;
            tx.execute("INSERT INTO child VALUES (2)", [])
        })
        .await
        .err()
        .ok_or("deferred foreign key committed")?;
    assert!(matches!(&error, WriteFailure::Gateway(error) if error.nothing_committed()));
    assert_eq!(
        error.to_string(),
        "storage failed; nothing was committed: FOREIGN KEY constraint failed"
    );
    let cause = error
        .source()
        .and_then(|source| source.downcast_ref::<rusqlite::Error>())
        .ok_or("SQLite commit cause was lost")?;
    assert!(
        matches!(cause, rusqlite::Error::SqliteFailure(code, _) if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY)
    );
    let store = owner.close().await?;
    let rows: i64 = store.connection().query_row(
        "SELECT (SELECT count(*) FROM parent) + (SELECT count(*) FROM child)",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(rows, 0);
    assert!(store.connection().is_autocommit());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_rollback_stops_the_writer_and_keeps_earlier_commits() -> TestResult {
    let ids = OsRandomIds::seed()?;
    let root = std::env::temp_dir().join(format!("gateway-fault-{}", ids.mint().as_str()));
    std::fs::create_dir(&root)?;
    let path = root.join("events.db");
    let store = EventStore::open(&path, "gateway-fault-fixture")?;
    store
        .connection()
        .execute_batch("CREATE TABLE probe (name TEXT PRIMARY KEY)")?;
    let owner = StoreGateway::start(store, GatewayConfig::default())?;
    let gateway = owner.handle();
    let insert = |name: &'static str| {
        move |tx: &crate::GovernedTransaction<'_>| {
            tx.execute("INSERT INTO probe (name) VALUES (?1)", [name])
        }
    };
    gateway
        .write_full(insert("durable"))
        .await
        .map_err(|error| error.to_string())?;
    let (started, running) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let handle = gateway.clone();
    let held = tokio::spawn(async move {
        handle
            .exclusive(move |_| {
                let _ = started.send(());
                let _ = wait.recv();
            })
            .await
    });
    tokio::task::spawn_blocking(move || running.recv()).await??;
    let handle = gateway.clone();
    let failing = tokio::spawn(async move {
        handle
            .exclusive(|store| {
                store
                    .connection()
                    .execute_batch("BEGIN IMMEDIATE; INSERT INTO probe (name) VALUES ('open')")
            })
            .await
    });
    // The queue is FIFO; `failing` must be ahead of `queued` in it.
    for _ in 0..5_000 {
        if gateway.queued() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(gateway.queued(), 1);
    let handle = gateway.clone();
    let queued = tokio::spawn(async move { handle.write_full(insert("queued")).await });
    for _ in 0..5_000 {
        if gateway.queued() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(gateway.queued(), 2);
    ROLLBACK_FAILS.store(true, Ordering::SeqCst);
    drop(release);
    held.await??;
    let failing = failing.await;
    ROLLBACK_FAILS.store(false, Ordering::SeqCst);
    let failing = failing?;
    assert!(
        matches!(failing, Err(GatewayError::WriterStopped(_))),
        "{failing:?}"
    );
    let queued = queued.await?;
    assert!(
        matches!(queued, Err(WriteFailure::Gateway(GatewayError::Closed))),
        "{queued:?}"
    );
    // The dead writer closed admission: reads stop too, before `close`.
    let read = gateway.read(|_| ()).await;
    assert_eq!(read, Err(GatewayError::Closed));
    assert_eq!(
        gateway.project_pooled(|_| ()).err(),
        Some(GatewayError::Closed)
    );
    let closed = owner.close().await;
    assert!(
        matches!(closed, Err(GatewayError::WriterStopped(_))),
        "{closed:?}"
    );
    let reopened = EventStore::open(&path, "gateway-fault-fixture")?;
    let names = {
        let mut statement = reopened
            .connection()
            .prepare("SELECT name FROM probe ORDER BY name")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    assert_eq!(names, ["durable"]);
    drop(reopened);
    let _removed = std::fs::remove_dir_all(&root);
    Ok(())
}

/// Dropping the gateway without `close`, with no handle left, ends the
/// writer: it drains, joins the checkpoint thread and releases the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_last_owner_drains_the_writer_and_joins_its_checkpoint_thread() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("events.db");
    let store = EventStore::open(&path, "gateway-drop-fixture")?;
    store
        .connection()
        .execute_batch("CREATE TABLE probe (name TEXT PRIMARY KEY)")?;
    let owner = StoreGateway::start(store, GatewayConfig::default())?;
    owner
        .handle()
        .write_full(|tx| tx.execute("INSERT INTO probe (name) VALUES ('kept')", []))
        .await
        .map_err(|error| error.to_string())?;
    let checkpoints = std::sync::Arc::clone(&owner.handle.checkpoints);
    assert!(checkpoints.stats().running);
    drop(owner);
    tokio::time::timeout(Duration::from_secs(10), async {
        while checkpoints.stats().running {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    let reopened = EventStore::open(&path, "gateway-drop-fixture")?;
    let kept: String = reopened
        .connection()
        .query_row("SELECT name FROM probe", [], |row| row.get(0))?;
    assert_eq!(kept, "kept");
    Ok(())
}

/// Poison leaves the gateway's admission state unknown, and unknown admits
/// nothing: neither a job nor a read gets past a poisoned admission lock.
#[test]
fn a_poisoned_admission_refuses_instead_of_admitting() {
    let admission = std::sync::Arc::new(super::Admission::default());
    let poisoner = std::sync::Arc::clone(&admission);
    let panicked = std::thread::spawn(move || {
        let _held = poisoner.closed.write();
        panic!("a panic while closing");
    })
    .join();
    assert!(panicked.is_err());
    let admitted = admission.admit((), |()| Ok::<_, (GatewayError, ())>(()));
    assert!(matches!(admitted, Err((GatewayError::Closed, ()))));
    admission.close();
    assert!(admission.closing());
}
