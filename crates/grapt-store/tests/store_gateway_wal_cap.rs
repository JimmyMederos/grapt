//! The writer's WAL cap through the gateway's public surface: a reader that
//! holds the WAL past the cap gets the next job refused before it begins,
//! and once the reader lets go the next write cuts the WAL and commits.
use grapt_store::gateway::{GatewayConfig, GatewayError, StoreGateway, WriteFailure};
use grapt_store::{EventStore, OsRandomIds};
use grapt_types::IdAuthority;
use rusqlite::{Connection, OpenFlags};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const CAP: u64 = 64 * 1024;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_holding_the_wal_past_its_cap_stalls_writes_until_it_lets_go() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root
        .path()
        .join(format!("{}.db", OsRandomIds::seed()?.mint().as_str()));
    let store = EventStore::open(&path, "wal-cap-fixture")?;
    store
        .connection()
        .execute_batch("CREATE TABLE probe (name TEXT PRIMARY KEY, body TEXT NOT NULL)")?;
    let owner = StoreGateway::start(
        store,
        GatewayConfig {
            wal_cap_bytes: CAP,
            ..GatewayConfig::default()
        },
    )?;
    let gateway = owner.handle();
    let insert = |name: &'static str, bytes: usize| {
        move |tx: &grapt_store::GovernedTransaction<'_>| {
            tx.execute(
                "INSERT INTO probe (name, body) VALUES (?1, ?2)",
                rusqlite::params![name, "x".repeat(bytes)],
            )
        }
    };
    // Opening the store may leave the WAL past the cap; with no reader yet,
    // this write's cut clears it.
    gateway
        .write_full(insert("warmup", 1))
        .await
        .map_err(|error| error.to_string())?;
    // The scrub every start owes would otherwise race the cuts counted below.
    assert!(gateway.scrub_wal_blocking(std::time::Duration::from_secs(20)));
    let base = gateway.checkpoints();
    let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    reader.execute_batch("BEGIN")?;
    let _: i64 = reader.query_row("SELECT COUNT(*) FROM probe", [], |row| row.get(0))?;
    gateway
        .write_full(insert("large", 4 * CAP as usize))
        .await
        .map_err(|error| error.to_string())?;
    let wal = path.with_file_name(format!(
        "{}-wal",
        path.file_name()
            .and_then(|name| name.to_str())
            .ok_or("name")?
    ));
    assert!(
        std::fs::metadata(&wal)?.len() > CAP,
        "the WAL never passed its cap"
    );

    let stalled = gateway.write_full(insert("stalled", 1)).await;
    assert!(
        matches!(
            &stalled,
            Err(WriteFailure::Gateway(GatewayError::StorageStalled))
        ),
        "{stalled:?}"
    );
    // Exclusive jobs are exempt from WalCap so maintenance/checkpoint work can
    // still run while normal writes remain refused with StorageStalled.
    let exclusive = gateway.exclusive(|_store| 7_u32).await;
    assert_eq!(exclusive, Ok(7_u32));
    let exclusive_blocking = gateway.exclusive_blocking(|_store| 9_u32);
    assert_eq!(exclusive_blocking, Ok(9_u32));
    let held = gateway.checkpoints();
    assert_eq!(
        (
            held.stalled,
            held.cuts - base.cuts,
            held.cuts_held - base.cuts_held
        ),
        (1, 1, 1)
    );

    reader.execute_batch("ROLLBACK")?;
    drop(reader);
    gateway
        .write_full(insert("after", 1))
        .await
        .map_err(|error| error.to_string())?;
    let after = gateway.checkpoints();
    assert_eq!(
        (
            after.stalled,
            after.cuts - base.cuts,
            after.cuts_held - base.cuts_held
        ),
        (1, 2, 1)
    );
    assert!(
        std::fs::metadata(&wal)?.len() <= CAP,
        "the cut left the WAL past its cap"
    );
    let names = gateway
        .read(|store| {
            let mut statement = store
                .connection()
                .prepare("SELECT name FROM probe ORDER BY name")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .await??;
    assert_eq!(names, ["after", "large", "warmup"]);
    drop(gateway);
    owner.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_handed_over_inside_a_transaction_is_rolled_back_before_the_cut() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("events.db");
    let store = EventStore::open(&path, "wal-cap-fixture")?;
    store.connection().execute_batch(
        "CREATE TABLE probe (name TEXT PRIMARY KEY, body TEXT NOT NULL);
         BEGIN; INSERT INTO probe (name, body) VALUES ('leaked', '');",
    )?;
    let owner = StoreGateway::start(
        store,
        GatewayConfig {
            wal_cap_bytes: 1,
            ..GatewayConfig::default()
        },
    )?;
    owner
        .handle()
        .write_full(|tx| tx.execute("INSERT INTO probe (name, body) VALUES ('kept', '')", []))
        .await
        .map_err(|error| error.to_string())?;
    let store = owner.close().await?;
    assert!(store.connection().is_autocommit());
    let names = {
        let mut statement = store
            .connection()
            .prepare("SELECT name FROM probe ORDER BY name")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    assert_eq!(names, ["kept"]);
    Ok(())
}

/// Closing any descriptor for the database drops every POSIX lock this
/// process holds on it, SQLite's included. The identity checks before each
/// job and each read must leave SQLite's lock in place.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_checks_keep_this_process_sqlite_lock_on_the_database() -> TestResult {
    use std::os::unix::fs::MetadataExt as _;
    let root = tempfile::tempdir()?;
    let path = root.path().join("events.db");
    let store = EventStore::open(&path, "wal-cap-fixture")?;
    store
        .connection()
        .execute_batch("CREATE TABLE probe (name TEXT PRIMARY KEY, body TEXT NOT NULL)")?;
    let (m, pid) = (std::fs::metadata(&path)?, std::process::id().to_string());
    let (maj, min, ino) = (libc::major(m.dev()), libc::minor(m.dev()), m.ino());
    let target = format!("{maj:02x}:{min:02x}:{ino}");
    let is_lock = |line: &str| {
        let mut f = line.strip_prefix("lock:").unwrap_or("").split_whitespace();
        f.nth(1) == Some("POSIX")
            && f.nth(2) == Some(pid.as_str())
            && f.next() == Some(target.as_str())
    };
    // Per-process fdinfo avoids global /proc/locks pagination skips.
    let held = || -> std::io::Result<bool> {
        Ok(std::fs::read_dir("/proc/self/fdinfo")?
            .filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok())
            .any(|text| text.lines().any(is_lock)))
    };
    assert!(held()?, "SQLite holds no POSIX lock on the database");
    // A one-byte cap measures the WAL, through the identity check, every job.
    let cfg = GatewayConfig {
        wal_cap_bytes: 1,
        ..Default::default()
    };
    let owner = StoreGateway::start(store, cfg)?;
    let gateway = owner.handle();
    for name in ["first", "second"] {
        gateway
            .write_full(move |tx| {
                tx.execute("INSERT INTO probe (name, body) VALUES (?1, '')", [name])
            })
            .await
            .map_err(|error| error.to_string())?;
    }
    let rows: i64 = gateway
        .read(|store| {
            store
                .connection()
                .query_row("SELECT COUNT(*) FROM probe", [], |row| row.get(0))
        })
        .await??;
    assert_eq!(rows, 2);
    assert!(held()?, "an identity check released SQLite's lock");
    drop(gateway);
    owner.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exclusive_jobs_succeed_under_exceeded_wal_cap_while_normal_writes_stall() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root
        .path()
        .join(format!("{}.db", OsRandomIds::seed()?.mint().as_str()));
    let store = EventStore::open(&path, "wal-cap-exclusive-fixture")?;
    store
        .connection()
        .execute_batch("CREATE TABLE probe (name TEXT PRIMARY KEY, body TEXT NOT NULL)")?;
    let owner = StoreGateway::start(
        store,
        GatewayConfig {
            wal_cap_bytes: CAP,
            ..GatewayConfig::default()
        },
    )?;
    let gateway = owner.handle();
    let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    reader.execute_batch("BEGIN")?;
    let _: i64 = reader.query_row("SELECT COUNT(*) FROM probe", [], |row| row.get(0))?;
    gateway
        .write_full(move |tx| {
            tx.execute(
                "INSERT INTO probe (name, body) VALUES ('large', ?1)",
                rusqlite::params!["x".repeat(4 * CAP as usize)],
            )
        })
        .await
        .map_err(|error| error.to_string())?;

    // Normal write is refused with StorageStalled while the WAL exceeds WalCap.
    let write_res = gateway
        .write_full(|tx| tx.execute("INSERT INTO probe (name, body) VALUES ('blocked', '')", []))
        .await;
    assert!(matches!(
        write_res,
        Err(WriteFailure::Gateway(GatewayError::StorageStalled))
    ));

    // Exclusive jobs (async and blocking) succeed despite the exceeded WalCap.
    let count: i64 = gateway
        .exclusive(|store| {
            store
                .connection()
                .query_row("SELECT COUNT(*) FROM probe", [], |row| row.get(0))
        })
        .await??;
    assert_eq!(count, 1);
    let count_blocking: i64 = gateway.exclusive_blocking(|store| {
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM probe", [], |row| row.get(0))
    })??;
    assert_eq!(count_blocking, 1);

    reader.execute_batch("ROLLBACK")?;
    drop(reader);
    drop(gateway);
    owner.close().await?;
    Ok(())
}
