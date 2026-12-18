use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn mid(raw: &str) -> MigrationId {
    match MigrationId::new(raw) {
        Some(i) => i,
        None => panic!("empty migration id"),
    }
}

#[test]
fn sc19_altered_backup_is_refused_by_verification() -> TestResult {
    let root = std::env::temp_dir().join(format!("grapt-altered-backup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root)?;
    let path = root.join("altered.db");
    std::fs::write(&path, b"not a sqlite database")?;
    assert!(verify_backup(&path, &authority::recovery_file(&path)?).is_err());
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

struct AddTable;
impl Migration for AddTable {
    fn id(&self) -> MigrationId {
        mid("20260808_add_widget")
    }
    fn up(&self, tx: &rusqlite::Transaction<'_>) -> Result<(), crate::MigrationStepError> {
        tx.execute_batch("CREATE TABLE widget (id TEXT PRIMARY KEY)")
            .map_err(crate::MigrationStepError::from)
    }
}
struct AddSecond;
impl Migration for AddSecond {
    fn id(&self) -> MigrationId {
        mid("20260808_add_second")
    }
    fn up(&self, tx: &rusqlite::Transaction<'_>) -> Result<(), crate::MigrationStepError> {
        tx.execute_batch("CREATE TABLE second (id TEXT PRIMARY KEY)")
            .map_err(crate::MigrationStepError::from)
    }
}
struct Boom;
impl Migration for Boom {
    fn id(&self) -> MigrationId {
        mid("20260808_boom")
    }
    fn up(&self, _tx: &rusqlite::Transaction<'_>) -> Result<(), crate::MigrationStepError> {
        Err(crate::MigrationStepError::Interrupted("boom"))
    }
}

fn scratch(name: &str) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("grapt-mig-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let db = dir.join("scratch.db");
    let conn = Connection::open(&db)?;
    conn.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY); INSERT INTO session VALUES ('ses_m1')",
    )?;
    Ok((dir, db))
}

fn user_version(db: &Path) -> Result<u32, Box<dyn std::error::Error>> {
    Ok(Connection::open(db)?.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

#[test]
fn applies_behind_a_unique_verified_backup_then_is_idempotent() -> TestResult {
    let (dir, db) = scratch("ok")?;
    let out = apply(&db, &dir, "0.0.1", &[&AddTable])?;
    let MigrationOutcome::Applied { applied, backup } = out else {
        panic!("expected Applied");
    };
    assert_eq!(applied, vec![AddTable.id()]);
    assert!(backup.backup.exists());
    assert!(backup.bytes > 0);
    assert_eq!(user_version(&db)?, 2, "first txn stamped the epoch");
    assert_eq!(
        apply(&db, &dir, "0.0.1", &[&AddTable])?,
        MigrationOutcome::AlreadyCurrent
    );

    // A later migration takes a NEW rollback point; the first is preserved.
    let out2 = apply(&db, &dir, "0.0.1", &[&AddTable, &AddSecond])?;
    let MigrationOutcome::Applied {
        backup: backup2, ..
    } = out2
    else {
        panic!("expected Applied");
    };
    assert_ne!(
        backup2.backup, backup.backup,
        "previous rollback point never overwritten"
    );
    assert!(backup.backup.exists());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn failed_first_migration_leaves_epoch_schema_and_journal_untouched() -> TestResult {
    let (dir, db) = scratch("fail")?;
    assert!(matches!(
        apply(&db, &dir, "0.0.1", &[&Boom]),
        Err(MigrationError::Failed { .. })
    ));
    assert_eq!(user_version(&db)?, 0, "no epoch stamp survives the failure");
    let conn = Connection::open(&db)?;
    let objects: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('rust_migration', 'engine_epoch')",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(objects, 0, "no journal or attribution left behind");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn concurrent_commit_after_backup_refuses_without_mutation() -> TestResult {
    let (dir, db) = scratch("stale")?;
    let db_for_hook = db.clone();
    let result = apply_inner(
        &db,
        &dir,
        "0.0.1",
        &[&AddTable],
        &crate::clock::SystemClock,
        Interrupt::AfterBackup(Box::new(move || {
            // A foreign connection commits between backup and the first
            // migration transaction: the snapshot no longer matches.
            let intruder = match Connection::open(&db_for_hook) {
                Ok(c) => c,
                Err(e) => panic!("intruder open: {e}"),
            };
            if let Err(e) = intruder.execute_batch("INSERT INTO session VALUES ('ses_intruder')") {
                panic!("intruder commit: {e}");
            }
        })),
    );
    assert!(matches!(result, Err(MigrationError::SnapshotStale)));
    // The stale backup file was removed: no apparent rollback point survives.
    let leftover_backups = std::fs::read_dir(&dir)?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".bak"))
        .count();
    assert_eq!(
        leftover_backups, 0,
        "stale backup must not survive as a rollback point"
    );
    assert_eq!(user_version(&db)?, 0, "refusal performed no mutation");
    let conn = Connection::open(&db)?;
    let objects: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('rust_migration', 'engine_epoch', 'widget')",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        objects, 0,
        "no journal/attribution/migration schema left behind"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

// ---------------------------------------------------------------------
// The crash-cut grid.
//
// Every cut below is a REAL interrupted run through `apply_inner`, not a
// hand-written marker row: the seam stops the run and the durable state is
// then read back from a fresh connection. What each one asserts is WHAT THE
// NEXT OPEN DOES, because that is the only thing an operator experiences.
// ---------------------------------------------------------------------

fn quarantine_of(db: &Path) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let conn = Connection::open(db)?;
    Ok(crate::quarantine::inspect(&conn)?.map(|q| {
        q.pending()
            .iter()
            .map(MigrationId::as_str)
            .collect::<Vec<_>>()
            .join(",")
    }))
}

fn journalled(db: &Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let conn = Connection::open(db)?;
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='rust_migration'",
        [],
        |r| r.get(0),
    )?;
    if exists == 0 {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare("SELECT id FROM rust_migration ORDER BY id")?;
    let rows = statement.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn cut(
    db: &Path,
    dir: &Path,
    interrupt: Interrupt,
) -> Result<MigrationError, Box<dyn std::error::Error>> {
    match apply_inner(
        db,
        dir,
        "0.0.1",
        &[&AddTable, &AddSecond],
        &crate::clock::SystemClock,
        interrupt,
    ) {
        Ok(outcome) => panic!("expected an interruption, got {outcome:?}"),
        Err(error) => Ok(error),
    }
}

#[test]
fn a_cut_before_the_first_transaction_leaves_the_database_unquarantined_and_untouched() -> TestResult
{
    let (dir, db) = scratch("cut-before-first")?;
    let error = cut(&db, &dir, Interrupt::BeforeFirstTransaction)?;
    assert!(matches!(
        error,
        MigrationError::Interrupted("before-first-transaction")
    ));
    assert_eq!(user_version(&db)?, 0, "no stamp survives the cut");
    assert_eq!(journalled(&db)?, Vec::<String>::new(), "no journal");
    assert_eq!(
        quarantine_of(&db)?,
        None,
        "nothing landed, so nothing is half-migrated and the marker must NOT exist"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_cut_before_a_commit_rolls_back_marker_journal_and_schema_together() -> TestResult {
    let (dir, db) = scratch("cut-before-commit")?;
    let error = cut(&db, &dir, Interrupt::BeforeCommitOf(0))?;
    assert!(matches!(
        error,
        MigrationError::Interrupted("before-commit")
    ));
    assert_eq!(user_version(&db)?, 0, "the stamp rolled back with the rest");
    assert_eq!(journalled(&db)?, Vec::<String>::new());
    assert_eq!(
        quarantine_of(&db)?,
        None,
        "the marker is written in the SAME transaction as the work it covers, so it \
         rolls back with it: an interruption before a commit leaves nothing to resume"
    );
    let conn = Connection::open(&db)?;
    let widget: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name = 'widget'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(widget, 0, "the migration's own schema change rolled back");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_cut_between_migrations_quarantines_the_database_and_the_next_open_refuses() -> TestResult {
    let (dir, db) = scratch("cut-between")?;
    let error = cut(&db, &dir, Interrupt::AfterCommitOf(0))?;
    assert!(matches!(error, MigrationError::Interrupted("after-commit")));
    assert_eq!(
        journalled(&db)?,
        vec!["20260808_add_widget".to_owned()],
        "the first migration is durable"
    );
    assert_eq!(
        quarantine_of(&db)?.as_deref(),
        Some("20260808_add_second"),
        "the marker names what is STILL owed, not what the run set out to do"
    );

    // THE POINT. Without the marker this database opens: its shape is
    // whatever the completed migrations left, and `verify_columns` plus the
    // target-shape probe can be satisfied by accident.
    match crate::write::EventStore::open(&db, "0.0.1") {
        Err(crate::write::WriteError::MigrationQuarantined { detail }) => {
            assert!(
                detail.contains("20260808_add_second"),
                "the refusal names the outstanding migration: {detail}"
            );
            assert!(
                detail.contains(".bak"),
                "and points at the verified rollback point: {detail}"
            );
        }
        Err(other) => panic!("expected MigrationQuarantined, got {other}"),
        Ok(_) => panic!(
            "a half-migrated database OPENED successfully: the interrupted run left no \n                 refusal, so an operator would have written into partially converted data"
        ),
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_completed_run_leaves_no_marker_and_the_database_opens() -> TestResult {
    let (dir, db) = scratch("cut-complete")?;
    apply(&db, &dir, "0.0.1", &[&AddTable, &AddSecond])?;
    assert_eq!(
        quarantine_of(&db)?,
        None,
        "the marker is cleared in the SAME transaction as the last migration"
    );
    // The scope inversion for the refusal above: the identical sequence,
    // run to completion, opens. So the refusal is attributable to the
    // unfinished run and not to anything else these migrations did.
    crate::write::EventStore::open(&db, "0.0.1")?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_quarantined_database_resumes_and_completes() -> TestResult {
    let (dir, db) = scratch("resume")?;
    cut(&db, &dir, Interrupt::AfterCommitOf(0))?;
    assert!(quarantine_of(&db)?.is_some());

    // Resume is re-running the set. Quarantine authorizes detection,
    // refusal and resumption — never an automatic re-drive: nothing here
    // repairs the database or replays the migration that already landed.
    let outcome = apply(&db, &dir, "0.0.1", &[&AddTable, &AddSecond])?;
    let MigrationOutcome::Applied { applied, .. } = outcome else {
        panic!("expected Applied on resume, got {outcome:?}");
    };
    assert_eq!(
        applied,
        vec![AddSecond.id()],
        "only the outstanding migration ran; the recorded one was not replayed"
    );
    assert_eq!(quarantine_of(&db)?, None);
    crate::write::EventStore::open(&db, "0.0.1")?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn a_cut_between_rebuild_steps_has_the_same_durable_outcome_as_a_cut_before_commit() -> TestResult {
    // The rebuild is the largest single statement sequence in this crate,
    // so "interrupted half way through the rebuild" deserves its own real
    // run. Its durable outcome is IDENTICAL to a cut before the commit —
    // the transaction rolls back either way — and this asserts that rather
    // than presenting two witnesses for one observable.
    let dir = std::env::temp_dir().join(format!("grapt-mig-rebuild-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let db = dir.join("scratch.db");
    {
        let conn = Connection::open(&db)?;
        conn.execute_batch(
            "CREATE TABLE event_sequence (aggregate_id TEXT PRIMARY KEY, seq INTEGER NOT NULL, owner_id TEXT);
             CREATE TABLE event (id TEXT PRIMARY KEY, aggregate_id TEXT NOT NULL, seq INTEGER NOT NULL,
                 created INTEGER NOT NULL, type TEXT NOT NULL, data TEXT NOT NULL,
                 FOREIGN KEY (aggregate_id) REFERENCES event_sequence(aggregate_id) ON DELETE CASCADE);
             INSERT INTO event_sequence VALUES ('ses_x', 0, NULL);
             INSERT INTO event VALUES ('evt_x','ses_x',0,1,'session.created.1','{}');",
        )?;
    }
    let set = crate::migrations::ProductionMigrations::load()?;

    crate::migrations::arm_interrupt_between_rebuild_steps();
    let result = apply(&db, &dir, "0.0.1", &set.as_slice());
    crate::migrations::disarm_interrupt_between_rebuild_steps();
    assert!(
        matches!(result, Err(MigrationError::Failed { .. })),
        "the interrupted rebuild is a typed failure, got {result:?}"
    );

    assert_eq!(user_version(&db)?, 0, "no ownership stamp survives");
    assert_eq!(journalled(&db)?, Vec::<String>::new());
    assert_eq!(
        quarantine_of(&db)?,
        None,
        "same outcome as a cut before commit"
    );
    let conn = Connection::open(&db)?;
    let rows: i64 = conn.query_row("SELECT COUNT(*) FROM event", [], |r| r.get(0))?;
    assert_eq!(rows, 1, "the source rows are exactly as they were");
    let rebuilt: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE '%_rebuilt'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(rebuilt, 0, "no half-built table survives the rollback");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn refuses_duplicates_and_unknown_recorded_ids_before_any_backup() -> TestResult {
    let (dir, db) = scratch("refuse")?;
    assert!(matches!(
        apply(&db, &dir, "0.0.1", &[&AddTable, &AddTable]),
        Err(MigrationError::DuplicateSupplied(_))
    ));
    // Simulate a newer engine's journal entry.
    {
        let conn = Connection::open(&db)?;
        conn.execute_batch(
            "CREATE TABLE rust_migration (id TEXT PRIMARY KEY, time_completed INTEGER NOT NULL);
             INSERT INTO rust_migration VALUES ('20990101_from_the_future', 0)",
        )?;
    }
    assert!(matches!(
        apply(&db, &dir, "0.0.1", &[&AddTable]),
        Err(MigrationError::UnknownRecorded(_))
    ));
    // No refusal path produced a backup file.
    let backups = std::fs::read_dir(&dir)?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".bak"))
        .count();
    assert_eq!(backups, 0, "refusals happen before any backup/mutation");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn interrupted_copy_is_exclusive_and_reclaimed_before_restart() -> TestResult {
    const CHILD: &str = "GRAPT_TEST_INTERRUPT_COPY";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let db = root.join("scratch.db");
        let partial = root.join("scratch.db.migration-stage/copy");
        preflight::with_migration_progress(
            move || {
                if partial.metadata().is_ok_and(|meta| meta.len() > 0) {
                    std::process::exit(86);
                }
            },
            || apply(&db, &root, "test", &[&AddTable]),
        )?;
        panic!("copy was never interrupted");
    }

    let root = tempfile::tempdir()?;
    let dir = root.path();
    let db = dir.join("scratch.db");
    Connection::open(&db)?.execute_batch(
        "PRAGMA journal_mode=WAL; CREATE TABLE payload(x); INSERT INTO payload VALUES(zeroblob(8388608))"
    )?;
    let stage = dir.join("scratch.db.migration-stage");
    for _ in 0..2 {
        let exit = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "persistence::migration_engine::tests::interrupted_copy_is_exclusive_and_reclaimed_before_restart"])
            .env(CHILD, dir)
            .status()?;
        assert_eq!(exit.code(), Some(86));
        assert!(journalled(&db)?.is_empty());
        assert!(stage.join("copy").metadata()?.len() < db.metadata()?.len());
        assert!(!std::fs::read_dir(dir)?
            .any(|e| e.is_ok_and(|e| e.path().extension().is_some_and(|s| s == "bak"))));
    }
    let owner = staging::Stage::create(&db, dir)?;
    assert!(staging::Stage::create(&db, dir).is_err());
    assert!(stage.join("copy").exists());
    drop(owner);
    let MigrationOutcome::Applied { backup, .. } = apply(&db, dir, "test", &[&AddTable])? else {
        panic!("missing recovery point");
    };
    assert_eq!(
        verify_backup(&backup.backup, &authority::recovery_file(&backup.backup)?)?,
        (backup.bytes, backup.fingerprint)
    );
    assert_eq!(journalled(&db)?, [AddTable.id().as_str()]);
    assert_eq!(
        std::fs::read_dir(&stage)?.count(),
        1,
        "only the lease remains"
    );
    apply(&db, dir, "test", &[&AddTable, &AddSecond])?;
    Ok(())
}

#[test]
fn stage_replacement_is_never_reclaimed() -> TestResult {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let db = dir.join("scratch.db");
    let owner = staging::Stage::create(&db, dir)?;
    let path = dir.join("scratch.db.migration-stage/copy");
    std::fs::rename(&path, dir.join("moved"))?;
    std::fs::write(&path, b"foreign")?;
    drop(owner);
    assert!(staging::Stage::create(&db, dir).is_err());
    assert_eq!(std::fs::read(&path)?, b"foreign");
    Ok(())
}

#[test]
fn a_kill_during_digest_never_publishes_even_a_complete_copy() -> TestResult {
    const CHILD: &str = "GRAPT_TEST_INTERRUPT_DIGEST";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let db = root.join("scratch.db");
        let bytes = db.metadata()?.len();
        let partial = root.join("scratch.db.migration-stage/copy");
        // The first callback at full length can be SQLITE_DONE. The next
        // one on this single-row fixture is inside the uncapped digest.
        let full = std::sync::atomic::AtomicBool::new(false);
        preflight::with_migration_progress(
            move || {
                if partial.metadata().is_ok_and(|meta| meta.len() == bytes)
                    && full.swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    std::process::exit(87);
                }
            },
            || apply(&db, &root, "test", &[&AddTable]),
        )?;
        panic!("verification never reported work");
    }
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let db = dir.join("scratch.db");
    Connection::open(&db)?
        .execute_batch("CREATE TABLE payload(x); INSERT INTO payload VALUES(zeroblob(12582912))")?;
    let exit = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "persistence::migration_engine::tests::a_kill_during_digest_never_publishes_even_a_complete_copy"])
        .env(CHILD, dir)
        .status()?;
    assert_eq!(exit.code(), Some(87));
    let copy = dir.join("scratch.db.migration-stage/copy");
    assert_eq!(copy.metadata()?.len(), db.metadata()?.len());
    assert!(journalled(&db)?.is_empty());
    assert_eq!(user_version(&db)?, 0);
    for entry in std::fs::read_dir(dir)? {
        assert_ne!(entry?.path().extension(), Some(std::ffi::OsStr::new("bak")));
    }
    // The next owner must take its own snapshot, even if the abandoned
    // scratch file is a full-size database that passes integrity_check.
    Connection::open(&db)?.execute("INSERT INTO payload VALUES ('later')", [])?;
    let MigrationOutcome::Applied { backup, .. } = apply(&db, dir, "test", &[&AddTable])? else {
        panic!("expected a new snapshot");
    };
    let snapshot =
        Connection::open_with_flags(backup.backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    assert_eq!(
        snapshot.query_row("SELECT COUNT(*) FROM payload", [], |row| row
            .get::<_, i64>(0))?,
        2
    );
    assert!(!copy.try_exists()?);
    Ok(())
}

#[test]
fn stale_cleanup_and_commit_refuse_a_substituted_publication() -> TestResult {
    for stale in [false, true] {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let db = dir.join("scratch.db");
        Connection::open(&db)?.execute("CREATE TABLE original(x)", [])?;
        let source = db.clone();
        let hook = move || {
            let replace = || -> TestResult {
                let parent = source.parent().ok_or("no backup directory")?;
                let mut found = false;
                for entry in std::fs::read_dir(parent)? {
                    let path = entry?.path();
                    if path.extension().is_some_and(|ext| ext == "bak") {
                        std::fs::rename(&path, parent.join("retained"))?;
                        std::fs::write(&path, b"foreign")?;
                        found = true;
                    }
                }
                assert!(found, "the hook must run after publication");
                if stale {
                    Connection::open(&source)?.execute("INSERT INTO original VALUES (1)", [])?;
                }
                Ok(())
            };
            if let Err(error) = replace() {
                panic!("substitution failed: {error}");
            }
        };
        let result = apply_inner(
            &db,
            dir,
            "test",
            &[&AddTable],
            &crate::clock::SystemClock,
            Interrupt::AfterBackup(Box::new(hook)),
        );
        if stale {
            assert!(matches!(result, Err(MigrationError::SnapshotStale)));
        } else {
            assert!(matches!(result, Err(MigrationError::PathIdentityChanged)));
        }
        let mut backups = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "bak") {
                backups.push(std::fs::read(path)?);
            }
        }
        assert_eq!(backups, [b"foreign"]);
        assert_eq!(user_version(&db)?, 0);
        assert!(journalled(&db)?.is_empty());
    }
    Ok(())
}

#[test]
fn private_stage_refuses_foreign_lease_and_sqlite_sidecars() -> TestResult {
    for name in ["lease", "copy-journal", "copy-shm", "copy-wal"] {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let db = dir.join("scratch.db");
        Connection::open(&db)?.execute("CREATE TABLE original(x)", [])?;
        let before = std::fs::read(&db)?;
        let stage = dir.join("scratch.db.migration-stage");
        drop(staging::Stage::create(&db, dir)?);
        let foreign = stage.join(name);
        std::fs::write(&foreign, b"unrelated bytes")?;
        assert!(apply(&db, dir, "test", &[&AddTable]).is_err());
        assert_eq!(std::fs::read(foreign)?, b"unrelated bytes");
        assert_eq!(std::fs::read(&db)?, before);
        assert!(!stage.join("copy").try_exists()?);
        assert!(!stage.join("owned").try_exists()?);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn private_stage_refuses_directory_and_file_symlinks_even_to_the_owned_inode() -> TestResult {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let db = dir.join("scratch.db");
    let stage = dir.join("scratch.db.migration-stage");
    let owner = staging::Stage::create(&db, dir)?;
    let copy = stage.join("copy");
    let witness = stage.join("owned");
    assert_eq!(stage.metadata()?.permissions().mode() & 0o777, 0o700);
    assert_eq!(copy.metadata()?.permissions().mode() & 0o777, 0o600);
    std::fs::remove_file(&copy)?;
    symlink(&witness, &copy)?;
    drop(owner);
    assert!(staging::Stage::create(&db, dir).is_err());
    assert_eq!(std::fs::read_link(&copy)?, witness);
    assert!(witness.try_exists()?);

    let moved = dir.join("moved");
    std::fs::rename(&stage, &moved)?;
    symlink(&moved, &stage)?;
    assert!(staging::Stage::create(&db, dir).is_err());
    assert!(moved.join("owned").try_exists()?);
    Ok(())
}

#[test]
fn observing_integrity_work_preserves_bounded_and_uncapped_walks() -> TestResult {
    use preflight::{DatabaseWalk, WalkBudget, WalkOutcome};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE payload(x);
         WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<50000)
         INSERT INTO payload SELECT x FROM n;",
    )?;
    preflight::with_migration_progress(
        move || {
            observed.fetch_add(1, Ordering::Relaxed);
        },
        || {
            assert!(matches!(
                preflight::walk_database(&mut conn, WalkBudget::Capped(1)),
                WalkOutcome::Finished(DatabaseWalk::BudgetSpent)
            ));
            assert_eq!(calls.load(Ordering::Relaxed), 0);
            assert!(matches!(
                preflight::walk_database(&mut conn, WalkBudget::Uncapped),
                WalkOutcome::Finished(DatabaseWalk::Clean)
            ));
            assert!(calls.load(Ordering::Relaxed) > 0);
            let finished = calls.load(Ordering::Relaxed);
            let total: i64 = conn.query_row("SELECT sum(x) FROM payload", [], |r| r.get(0))?;
            assert_eq!(total, 1_250_025_000);
            assert_eq!(
                calls.load(Ordering::Relaxed),
                finished,
                "walk handler outlived the walk"
            );
            Ok::<_, rusqlite::Error>(())
        },
    )?;
    let finished = calls.load(Ordering::Relaxed);
    preflight::advanced();
    assert_eq!(
        calls.load(Ordering::Relaxed),
        finished,
        "observer leaked into another open"
    );
    Ok(())
}

#[test]
fn publication_lost_during_schema_work_rolls_back_the_marker_and_schema() -> TestResult {
    struct MoveBackup(PathBuf);
    impl Migration for MoveBackup {
        fn id(&self) -> MigrationId {
            mid("20260808_move_backup")
        }
        fn up(&self, tx: &rusqlite::Transaction<'_>) -> Result<(), crate::MigrationStepError> {
            tx.execute_batch("CREATE TABLE provisional(x)")?;
            let replace = || -> std::io::Result<()> {
                for entry in std::fs::read_dir(&self.0)? {
                    let path = entry?.path();
                    if path.extension().is_some_and(|ext| ext == "bak") {
                        std::fs::rename(&path, self.0.join("held"))?;
                        std::fs::write(path, b"other")?;
                    }
                }
                Ok(())
            };
            if let Err(error) = replace() {
                panic!("could not move the rollback point: {error}");
            }
            Ok(())
        }
    }
    let root = tempfile::tempdir()?;
    let db = root.path().join("scratch.db");
    Connection::open(&db)?.execute("CREATE TABLE original(x)", [])?;
    let result = apply(
        &db,
        root.path(),
        "test",
        &[&MoveBackup(root.path().to_owned()), &AddSecond],
    );
    assert!(matches!(result, Err(MigrationError::PathIdentityChanged)));
    assert!(journalled(&db)?.is_empty());
    assert_eq!(quarantine_of(&db)?, None);
    assert_eq!(user_version(&db)?, 0);
    let conn = Connection::open(&db)?;
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='provisional'",
            [],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    Ok(())
}

fn stage_entries(stage: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(stage)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

#[test]
fn a_kill_during_wal_conversion_leaves_sidecars_the_next_owner_reclaims() -> TestResult {
    const CHILD: &str = "GRAPT_TEST_INTERRUPT_WAL_CONVERSION";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let db = root.join("scratch.db");
        let _stage = staging::Stage::create(&db, &root)?;
        // A copied WAL-mode header opens the copy in WAL mode. SQLite holds
        // both sidecars until the conversion back to rollback mode closes.
        let copy = Connection::open(root.join("scratch.db.migration-stage/copy"))?;
        copy.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x); INSERT INTO t VALUES(1)")?;
        std::process::exit(88);
    }
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let db = dir.join("scratch.db");
    Connection::open(&db)?.execute_batch(
        "PRAGMA journal_mode=WAL; CREATE TABLE payload(x); INSERT INTO payload VALUES(1)",
    )?;
    let exit = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "persistence::migration_engine::tests::a_kill_during_wal_conversion_leaves_sidecars_the_next_owner_reclaims"])
        .env(CHILD, dir)
        .status()?;
    assert_eq!(exit.code(), Some(88));
    let stage = dir.join("scratch.db.migration-stage");
    assert_eq!(
        stage_entries(&stage)?,
        ["copy", "copy-shm", "copy-wal", "lease", "owned"]
    );
    let MigrationOutcome::Applied { backup, .. } = apply(&db, dir, "test", &[&AddTable])? else {
        panic!("missing recovery point");
    };
    assert_eq!(
        verify_backup(&backup.backup, &authority::recovery_file(&backup.backup)?)?,
        (backup.bytes, backup.fingerprint)
    );
    assert_eq!(journalled(&db)?, [AddTable.id().as_str()]);
    assert_eq!(stage_entries(&stage)?, ["lease"]);
    Ok(())
}

#[test]
fn every_partial_crash_state_in_the_private_stage_is_reclaimed() -> TestResult {
    type Crash = fn(&Path) -> std::io::Result<()>;
    let states: [(&str, Crash); 5] = [
        // Killed between the two removals: only the pin remains.
        ("only owned", |stage| {
            std::fs::write(stage.join("owned"), b"partial page")
        }),
        // Killed between creating the copy and pinning it.
        ("only copy", |stage| {
            std::fs::write(stage.join("copy"), b"SQLite format 3\0")
        }),
        // Killed between creating the directory and the lease.
        ("no lease", |stage| {
            std::fs::remove_file(stage.join("lease"))
        }),
        ("empty lease", |stage| {
            std::fs::write(stage.join("lease"), b"")
        }),
        ("partial lease", |stage| {
            std::fs::write(stage.join("lease"), &scratch::LEASE[..9])
        }),
    ];
    for (state, crash) in states {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let db = dir.join("scratch.db");
        Connection::open(&db)?.execute("CREATE TABLE original(x)", [])?;
        let stage = dir.join("scratch.db.migration-stage");
        drop(staging::Stage::create(&db, dir)?);
        crash(&stage)?;
        let outcome = apply(&db, dir, "test", &[&AddTable]);
        assert!(
            matches!(outcome, Ok(MigrationOutcome::Applied { .. })),
            "{state}: {outcome:?}"
        );
        assert_eq!(stage_entries(&stage)?, ["lease"], "{state}");
        assert_eq!(
            std::fs::read(stage.join("lease"))?,
            scratch::LEASE,
            "{state}"
        );
        assert_eq!(journalled(&db)?, [AddTable.id().as_str()], "{state}");
    }
    Ok(())
}

#[test]
fn without_hard_links_a_verified_second_file_is_published() -> TestResult {
    struct Links;
    impl Drop for Links {
        fn drop(&mut self) {
            staging::NO_HARD_LINKS.set(false);
        }
    }
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let db = dir.join("scratch.db");
    Connection::open(&db)?
        .execute_batch("CREATE TABLE payload(x); INSERT INTO payload VALUES(zeroblob(5000000))")?;
    let _links = Links;
    staging::NO_HARD_LINKS.set(true);
    let MigrationOutcome::Applied { backup, .. } = apply(&db, dir, "test", &[&AddTable])? else {
        panic!("missing recovery point");
    };
    assert_eq!(
        verify_backup(&backup.backup, &authority::recovery_file(&backup.backup)?)?,
        (backup.bytes, backup.fingerprint)
    );
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::MetadataExt::nlink(&backup.backup.metadata()?),
        1
    );
    assert_eq!(
        stage_entries(&dir.join("scratch.db.migration-stage"))?,
        ["lease"]
    );
    // The substitution checks still hold for the copied publication.
    staging::NO_HARD_LINKS.set(true);
    let next = dir.join("next.db");
    Connection::open(&next)?.execute("CREATE TABLE original(x)", [])?;
    let result = apply(
        &next,
        dir,
        "test",
        &[
            &MoveBackupNamed(dir.to_owned(), "next.db.pre-rust-migration."),
            &AddSecond,
        ],
    );
    assert!(
        matches!(result, Err(MigrationError::PathIdentityChanged)),
        "{result:?}"
    );
    assert!(journalled(&next)?.is_empty());
    Ok(())
}

/// Moves this database's published backup aside and puts other bytes at its name.
struct MoveBackupNamed(PathBuf, &'static str);

impl Migration for MoveBackupNamed {
    fn id(&self) -> MigrationId {
        mid("20260808_move_named_backup")
    }
    fn up(&self, tx: &rusqlite::Transaction<'_>) -> Result<(), crate::MigrationStepError> {
        tx.execute_batch("CREATE TABLE provisional(x)")?;
        let replace = || -> std::io::Result<()> {
            for entry in std::fs::read_dir(&self.0)? {
                let path = entry?.path();
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                if name.is_some_and(|n| n.starts_with(self.1) && n.ends_with(".bak")) {
                    std::fs::rename(&path, self.0.join("held"))?;
                    std::fs::write(path, b"other")?;
                }
            }
            Ok(())
        };
        if let Err(error) = replace() {
            panic!("could not move the rollback point: {error}");
        }
        Ok(())
    }
}

#[test]
fn unsupported_hard_links_are_recognized_and_other_failures_are_not() {
    use std::io::{Error, ErrorKind};
    for kind in [
        ErrorKind::Unsupported,
        ErrorKind::CrossesDevices,
        ErrorKind::PermissionDenied,
    ] {
        assert!(staging::link_unsupported(&Error::from(kind)), "{kind:?}");
    }
    #[cfg(unix)]
    for code in [libc::EXDEV, libc::EPERM, libc::EACCES, libc::EOPNOTSUPP] {
        assert!(
            staging::link_unsupported(&Error::from_raw_os_error(code)),
            "{code}"
        );
    }
    for kind in [
        ErrorKind::NotFound,
        ErrorKind::AlreadyExists,
        ErrorKind::StorageFull,
    ] {
        assert!(!staging::link_unsupported(&Error::from(kind)), "{kind:?}");
    }
}

#[test]
fn a_heartbeat_reports_only_while_its_blocking_call_runs() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    preflight::with_migration_progress(
        move || {
            observed.fetch_add(1, Ordering::Relaxed);
        },
        || {
            preflight::during(|| std::thread::sleep(Duration::from_millis(2_500)));
            let during = calls.load(Ordering::Relaxed);
            assert!(during >= 2, "{during}");
            std::thread::sleep(Duration::from_millis(1_500));
            assert_eq!(
                calls.load(Ordering::Relaxed),
                during,
                "heartbeat outlived its call"
            );
            // An unwinding call stops its heartbeat instead of hanging the scope.
            let unwound = std::panic::catch_unwind(|| preflight::during(|| panic!("fsync failed")));
            assert!(unwound.is_err());
        },
    );
    // Without an observer the call runs without a heartbeat thread.
    assert_eq!(preflight::during(|| 7), 7);
}

/// A database that needs `AddTable`, and its stage left by a completed owner.
fn leased(dir: &Path) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let db = dir.join("scratch.db");
    Connection::open(&db)?.execute("CREATE TABLE original(x)", [])?;
    drop(staging::Stage::create(&db, dir)?);
    Ok((db, dir.join("scratch.db.migration-stage")))
}

fn backups(dir: &Path) -> std::io::Result<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir(dir)? {
        if entry?.path().extension().is_some_and(|ext| ext == "bak") {
            count += 1;
        }
    }
    Ok(count)
}

#[test]
fn an_incomplete_lease_beside_scratch_files_never_removes_them() -> TestResult {
    type Lease = fn(&Path) -> std::io::Result<()>;
    let leases: [(&str, Lease); 3] = [
        ("no lease", |stage| {
            std::fs::remove_file(stage.join("lease"))
        }),
        ("empty lease", |stage| {
            std::fs::write(stage.join("lease"), b"")
        }),
        ("partial lease", |stage| {
            std::fs::write(stage.join("lease"), &scratch::LEASE[..9])
        }),
    ];
    for (state, lease) in leases {
        for payload in ["copy", "owned", "copy-wal", scratch::UNPUBLISHED, "foreign"] {
            let root = tempfile::tempdir()?;
            let (db, stage) = leased(root.path())?;
            let before = std::fs::read(&db)?;
            std::fs::write(stage.join(payload), b"kept")?;
            lease(&stage)?;
            let entries = stage_entries(&stage)?;
            let outcome = apply(&db, root.path(), "test", &[&AddTable]);
            assert!(outcome.is_err(), "{state}, {payload}: {outcome:?}");
            assert_eq!(stage_entries(&stage)?, entries, "{state}, {payload}");
            assert_eq!(std::fs::read(stage.join(payload))?, b"kept");
            assert_eq!(std::fs::read(&db)?, before);
        }
    }
    Ok(())
}

#[test]
fn a_name_linked_from_elsewhere_is_never_removed() -> TestResult {
    for name in [
        "lease",
        "copy-journal",
        "copy-wal",
        "copy-shm",
        scratch::UNPUBLISHED,
    ] {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let (db, stage) = leased(dir)?;
        // A copy left alone, which the next owner would otherwise reclaim.
        std::fs::write(stage.join("copy"), b"SQLite format 3\0")?;
        let foreign = dir.join("foreign");
        if name == "lease" {
            std::fs::write(&foreign, scratch::LEASE)?;
            std::fs::remove_file(stage.join("lease"))?;
        } else {
            std::fs::write(&foreign, b"kept")?;
        }
        std::fs::hard_link(&foreign, stage.join(name))?;
        let entries = stage_entries(&stage)?;
        let outcome = apply(&db, dir, "test", &[&AddTable]);
        assert!(outcome.is_err(), "{name}: {outcome:?}");
        assert_eq!(stage_entries(&stage)?, entries, "{name}");
        assert!(foreign.try_exists()?, "{name}");
        assert_eq!(backups(dir)?, 0, "{name}");
    }
    Ok(())
}

#[test]
fn a_pinned_pair_is_reclaimed_only_when_no_other_name_is_foreign() -> TestResult {
    for (other, reclaimed) in [
        (None, true),
        (Some("scratch.db.pre-rust-migration.1.2.bak"), true),
        (Some("unrelated"), false),
        (Some("scratch.db.pre-rust-migration.x.2.bak"), false),
    ] {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let (db, stage) = leased(dir)?;
        std::fs::write(stage.join("copy"), b"SQLite format 3\0")?;
        std::fs::hard_link(stage.join("copy"), stage.join("owned"))?;
        if let Some(other) = other {
            std::fs::hard_link(stage.join("copy"), dir.join(other))?;
        }
        let outcome = apply(&db, dir, "test", &[&AddTable]);
        assert_eq!(outcome.is_ok(), reclaimed, "{other:?}: {outcome:?}");
        assert_eq!(stage.join("owned").try_exists()?, !reclaimed, "{other:?}");
        if let Some(other) = other {
            assert_eq!(std::fs::read(dir.join(other))?, b"SQLite format 3\0");
        }
    }
    Ok(())
}

#[test]
fn a_lone_pin_needs_a_backup_named_exactly_as_published() -> TestResult {
    for (name, reclaimed) in [
        ("scratch.db.pre-rust-migration.1.2.bak", true),
        ("scratch.db.pre-rust-migration.-1.2-1024.bak", true),
        ("scratch.db.pre-rust-migration.anything.bak", false),
        ("scratch.db.pre-rust-migration.1.2.3.bak", false),
        ("scratch.db.pre-rust-migration.01.2.bak", false),
        ("scratch.db.pre-rust-migration.1.+2.bak", false),
        ("scratch.db.pre-rust-migration.1.0.bak", false),
        ("scratch.db.pre-rust-migration.1.2-0.bak", false),
        ("scratch.db.pre-rust-migration.1.2-1025.bak", false),
        ("scratch.db.pre-rust-migration..bak", false),
        ("other.db.pre-rust-migration.1.2.bak", false),
        ("unrelated", false),
    ] {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let (db, stage) = leased(dir)?;
        std::fs::write(dir.join(name), b"kept")?;
        std::fs::hard_link(dir.join(name), stage.join("owned"))?;
        let outcome = apply(&db, dir, "test", &[&AddTable]);
        assert_eq!(outcome.is_ok(), reclaimed, "{name}: {outcome:?}");
        assert_eq!(std::fs::read(dir.join(name))?, b"kept");
        assert_eq!(stage.join("owned").try_exists()?, !reclaimed, "{name}");
    }
    // A lone symlink is never reclaimed, whatever it names.
    #[cfg(unix)]
    {
        let root = tempfile::tempdir()?;
        let (db, stage) = leased(root.path())?;
        std::fs::write(root.path().join("target"), b"kept")?;
        std::os::unix::fs::symlink(root.path().join("target"), stage.join("copy"))?;
        assert!(staging::Stage::create(&db, root.path()).is_err());
        assert_eq!(std::fs::read(stage.join("copy"))?, b"kept");
    }
    Ok(())
}

#[test]
fn an_interrupted_fallback_copy_leaves_no_backup_and_is_reclaimed() -> TestResult {
    const CHILD: &str = "GRAPT_TEST_INTERRUPT_FALLBACK_COPY";
    struct Links;
    impl Drop for Links {
        fn drop(&mut self) {
            staging::NO_HARD_LINKS.set(false);
        }
    }
    let _links = Links;
    staging::NO_HARD_LINKS.set(true);
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let db = root.join("scratch.db");
        let unpublished = root
            .join("scratch.db.migration-stage")
            .join(scratch::UNPUBLISHED);
        preflight::with_migration_progress(
            move || {
                if unpublished.metadata().is_ok_and(|meta| meta.len() > 0) {
                    std::process::exit(87);
                }
            },
            || apply(&db, &root, "test", &[&AddTable]),
        )?;
        panic!("the fallback copy was never interrupted");
    }

    let root = tempfile::tempdir()?;
    let dir = root.path();
    let db = dir.join("scratch.db");
    Connection::open(&db)?
        .execute_batch("CREATE TABLE payload(x); INSERT INTO payload VALUES(zeroblob(8388608))")?;
    let exit = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "persistence::migration_engine::tests::an_interrupted_fallback_copy_leaves_no_backup_and_is_reclaimed"])
        .env(CHILD, dir)
        .status()?;
    assert_eq!(exit.code(), Some(87));
    let stage = dir.join("scratch.db.migration-stage");
    assert_eq!(
        backups(dir)?,
        0,
        "an unverified copy never takes a backup name"
    );
    assert_eq!(
        stage_entries(&stage)?,
        ["copy", "lease", scratch::UNPUBLISHED]
    );
    assert!(journalled(&db)?.is_empty());

    let MigrationOutcome::Applied { backup, .. } = apply(&db, dir, "test", &[&AddTable])? else {
        panic!("missing recovery point");
    };
    assert_eq!(
        verify_backup(&backup.backup, &authority::recovery_file(&backup.backup)?)?,
        (backup.bytes, backup.fingerprint)
    );
    assert_eq!(backups(dir)?, 1);
    assert_eq!(stage_entries(&stage)?, ["lease"]);
    assert_eq!(journalled(&db)?, [AddTable.id().as_str()]);
    Ok(())
}

#[test]
fn only_volumes_without_acls_may_skip_stage_hardening() {
    use staging::access::{acl_free_file_system, file_system_of, owner_rights_only};
    use std::ffi::OsStr;
    for name in ["FAT", "FAT12", "fat16", "FAT32", "exFAT", "EXFAT"] {
        assert!(acl_free_file_system(OsStr::new(name)), "{name}");
    }
    for name in ["NTFS", "ReFS", "CSVFS", "UDF", "FAT32X", ""] {
        assert!(!acl_free_file_system(OsStr::new(name)), "{name}");
    }
    // These drive spellings are the scanner's listed examples for this file.
    let mounts = [
        (r"C:\", "NTFS"),
        (r"c:\M\", "FAT32"),
        (r"\\?\Volume{1}\", "FAT"),
    ];
    for (path, volume) in [
        (r"\\?\C:\s", Some("NTFS")),
        (r"c:\s", Some("NTFS")),
        (r"\\?\C:\m\s", Some("FAT32")),
        ("C:/m/s", Some("FAT32")),
        (r"C:\mx\s", Some("NTFS")),
        (r"\\?\UNC\server\share\s", None),
        (r"\\server\share\s", None),
        (r"D:\s", None),
    ] {
        let mounts = mounts.iter().map(|(m, f)| (Path::new(*m), OsStr::new(*f)));
        assert_eq!(
            file_system_of(Path::new(path), mounts),
            volume.map(OsStr::new),
            "{path}"
        );
    }
    let utf16 =
        |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    for (sddl, private) in [
        ("D:PAI(A;OICI;FA;;;OW)", true),
        ("D:P(A;CIOI;0x1f01ff;;;S-1-3-4)", true),
        ("D:PAI(A;OICI;FA;;;OW)S:AI(ML;;NW;;;LW)", true),
        ("D:PAI(A;OICI;FA;;;WD)", false),
        ("D:PAI(A;OICI;FA;;;OW)(A;OICI;0x1301bf;;;AU)", false),
        ("D:PAI(A;OICIID;FA;;;OW)", false),
        ("D:AI(A;OICI;FA;;;OW)", false),
        ("D:PAI(D;OICI;FA;;;OW)", false),
        ("D:PAI(A;OICI;GR;;;OW)", false),
        ("D:PAI(A;OICI;FA;x;;OW)", false),
        ("D:PNO_ACCESS_CONTROL", false),
        ("D:PAI(A;OICI;FA;;;OW)O:BA", false),
        ("O:BAD:PAI(A;OICI;FA;;;OW)", false),
        ("D:PAI", false),
    ] {
        let saved = utf16(&format!("\u{feff}stage\r\n{sddl}\r\n"));
        assert_eq!(owner_rights_only(&saved), private, "{sddl}");
    }
    let ascii = b"stage\r\nD:PAI(A;OICI;FA;;;OW)\r\n";
    for bad in [&b""[..], b"D", &[0x00, 0xD8], &utf16("stage\r\n"), ascii] {
        assert!(!owner_rights_only(bad), "{bad:?}");
    }
}

#[test]
fn a_restart_reclaims_its_own_scratch_from_a_nearly_full_volume() -> TestResult {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let (db, stage) = leased(dir)?;
    Connection::open(&db)?.execute("INSERT INTO original VALUES (zeroblob(1048576))", [])?;
    assert_eq!(scratch::reclaimable(&db, dir), 0);
    // A killed backup left its pinned copy filling the volume.
    std::fs::write(stage.join("copy"), vec![1u8; 1 << 20])?;
    std::fs::hard_link(stage.join("copy"), stage.join("owned"))?;
    // Neither a name outside the stage nor an incomplete lease frees anything.
    std::fs::hard_link(stage.join("copy"), dir.join("elsewhere"))?;
    assert_eq!(scratch::reclaimable(&db, dir), 0);
    std::fs::remove_file(dir.join("elsewhere"))?;
    // A foreign-linked sidecar prevents reclamation of the whole pinned pair.
    std::fs::write(dir.join("foreign-wal"), b"foreign")?;
    std::fs::hard_link(dir.join("foreign-wal"), stage.join("copy-wal"))?;
    assert_eq!(scratch::reclaimable(&db, dir), 0);
    std::fs::remove_file(stage.join("copy-wal"))?;
    std::fs::remove_file(dir.join("foreign-wal"))?;
    // Windows SDDL verification requires minimal %TEMP% headroom before reclamation.
    preflight::AVAILABLE.set(Some(preflight::ACL_VERIFY_HEADROOM_BYTES - 1));
    assert!(!preflight::has_acl_verify_headroom());
    preflight::AVAILABLE.set(Some(preflight::ACL_VERIFY_HEADROOM_BYTES));
    assert!(preflight::has_acl_verify_headroom());
    preflight::AVAILABLE.set(None);
    std::fs::write(stage.join("lease"), &scratch::LEASE[..9])?;
    assert_eq!(scratch::reclaimable(&db, dir), 0);
    std::fs::write(stage.join("lease"), scratch::LEASE)?;
    let reclaimable = scratch::reclaimable(&db, dir);
    let needed = db.metadata()?.len();
    assert!(reclaimable >= 1 << 20, "{reclaimable}");
    preflight::AVAILABLE.set(Some(needed - (1 << 19)));
    assert_eq!(
        preflight::staged_backup(&db, &db.metadata()?, 0).capacity,
        preflight::BackupCapacity::Insufficient
    );
    let plan = preflight::MigrationPlan::new(
        vec![AddTable.id()],
        preflight::future_backup(&db, &db.metadata()?),
    );
    let handle = authority::database_file_handle(&db)?;
    let clock = crate::clock::SystemClock;
    let outcome =
        authority::apply_authorized_with_clock(&db, "test", &[&AddTable], &clock, &plan, &handle);
    preflight::AVAILABLE.set(None);
    assert!(
        matches!(outcome, Ok(MigrationOutcome::Applied { .. })),
        "{outcome:?}"
    );
    assert_eq!(stage_entries(&stage)?, ["lease"]);
    Ok(())
}

#[test]
fn a_stage_releases_its_names_only_as_reclamation_would() -> TestResult {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let (db, stage) = leased(dir)?;
    let owner = staging::Stage::create(&db, dir)?;
    std::fs::write(stage.join("copy"), vec![1u8; 1 << 16])?;
    // A name linked from elsewhere keeps the pair, as reclamation keeps it.
    std::fs::hard_link(stage.join("copy"), dir.join("elsewhere"))?;
    drop(owner);
    assert_eq!(stage_entries(&stage)?, ["copy", "lease", "owned"]);
    assert!(staging::Stage::create(&db, dir).is_err());
    assert_eq!(std::fs::read(dir.join("elsewhere"))?.len(), 1 << 16);
    // Once that name is gone the pair is scratch again: credited, reclaimed.
    std::fs::remove_file(dir.join("elsewhere"))?;
    assert!(scratch::reclaimable(&db, dir) >= 1 << 16);
    drop(staging::Stage::create(&db, dir)?);
    assert_eq!(stage_entries(&stage)?, ["lease"]);
    assert_eq!(scratch::reclaimable(&db, dir), 0);
    // A foreign-linked sidecar stops Stage::drop before removing copy/owned (no orphan).
    let owner2 = staging::Stage::create(&db, dir)?;
    std::fs::write(stage.join("copy"), vec![2u8; 4096])?;
    std::fs::write(dir.join("foreign-sidecar"), b"keep")?;
    std::fs::hard_link(dir.join("foreign-sidecar"), stage.join("copy-wal"))?;
    drop(owner2);
    assert_eq!(
        stage_entries(&stage)?,
        ["copy", "copy-wal", "lease", "owned"]
    );
    std::fs::remove_file(stage.join("copy-wal"))?;
    std::fs::remove_file(dir.join("foreign-sidecar"))?;
    drop(staging::Stage::create(&db, dir)?);
    assert_eq!(stage_entries(&stage)?, ["lease"]);
    // A completed run releases the copy and its pin but keeps the backup.
    let MigrationOutcome::Applied { backup, .. } = apply(&db, dir, "test", &[&AddTable])? else {
        panic!("missing recovery point");
    };
    assert_eq!(stage_entries(&stage)?, ["lease"]);
    assert_eq!(
        verify_backup(&backup.backup, &authority::recovery_file(&backup.backup)?)?,
        (backup.bytes, backup.fingerprint)
    );
    Ok(())
}

#[test]
fn a_fallback_publication_never_replaces_a_file_at_its_name() -> TestResult {
    let root = tempfile::tempdir()?;
    let [ours, taken, free] = ["ours", "taken", "free"].map(|name| root.path().join(name));
    std::fs::write(&ours, b"verified")?;
    std::fs::write(&taken, b"foreign")?;
    let refused = staging::rename_new(&ours, &taken).map_err(|error| error.kind());
    assert_eq!(refused, Err(std::io::ErrorKind::AlreadyExists));
    assert_eq!(std::fs::read(&taken)?, b"foreign");
    staging::rename_new(&ours, &free)?;
    assert_eq!(
        (std::fs::read(&free)?, ours.try_exists()?),
        (b"verified".to_vec(), false)
    );
    Ok(())
}

#[test]
fn a_staged_backup_counts_as_the_room_preflight_granted() {
    use preflight::{capacity, BackupCapacity as Room};
    // 100 bytes with 250 free; staging without hard links holds 200 of them.
    assert_eq!(capacity(Ok(250), 100, 0), Room::Sufficient);
    assert_eq!(capacity(Ok(50), 100, 0), Room::Insufficient);
    assert_eq!(capacity(Ok(50), 100, 200), Room::Sufficient);
    assert_eq!(capacity(Ok(10), 100, 80), Room::Insufficient);
    let unknown = capacity(Err(std::io::Error::other("unmeasured")), 100, 200);
    assert_eq!(unknown, Room::Unreadable);
}

#[test]
fn reclaimable_credits_nothing_when_unpublished_or_sidecars_block_reclaim() -> TestResult {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let (db, stage) = leased(dir)?;
    std::fs::write(stage.join("copy"), vec![1u8; 1 << 16])?;
    std::fs::hard_link(stage.join("copy"), stage.join("owned"))?;
    std::fs::write(dir.join("foreign-unpub"), b"keep")?;
    std::fs::hard_link(dir.join("foreign-unpub"), stage.join("unpublished"))?;
    assert_eq!(scratch::reclaimable(&db, dir), 0);
    std::fs::remove_file(stage.join("unpublished"))?;
    std::fs::remove_file(dir.join("foreign-unpub"))?;
    assert!(scratch::reclaimable(&db, dir) >= 1 << 16);
    std::fs::write(dir.join("foreign-wal"), b"keep")?;
    std::fs::hard_link(dir.join("foreign-wal"), stage.join("copy-wal"))?;
    assert_eq!(scratch::reclaimable(&db, dir), 0);
    std::fs::remove_file(stage.join("copy-wal"))?;
    std::fs::remove_file(dir.join("foreign-wal"))?;
    assert!(scratch::reclaimable(&db, dir) >= 1 << 16);
    drop(staging::Stage::create(&db, dir)?);
    assert_eq!(stage_entries(&stage)?, ["lease"]);
    std::fs::write(stage.join("copy-wal"), vec![2u8; 4096])?;
    assert_eq!(scratch::reclaimable(&db, dir), 0);
    std::fs::remove_file(stage.join("copy-wal"))?;
    Ok(())
}
