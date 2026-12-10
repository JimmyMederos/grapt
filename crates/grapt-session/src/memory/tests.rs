use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::EventStore;
use grapt_types::memory::strip_windows_verbatim_prefix;
use grapt_types::path::windows_comparison_key;
use grapt_types::{
    ClockAuthority, DeterministicAuthorities, IdAuthority, IdToken, LocationRef, Platform,
    ProjectId, Timestamp,
};

use crate::{create_session, SessionListProjector, SessionSeed};

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug)]
struct FixedClock(i64);

impl ClockAuthority for FixedClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.0)
    }
}

#[derive(Debug, Default)]
struct SeqIds(AtomicU64);

impl IdAuthority for SeqIds {
    fn mint(&self) -> IdToken {
        let next = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        IdToken::new(format!("id{next:012}")).unwrap_or_else(|| unreachable!())
    }
}

fn setup_store(tmp: &std::path::Path) -> TestResult<(EventStore, FilesystemArtifactStore)> {
    let mut store = EventStore::open_in_memory()?;
    {
        let tx = store.governed_transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_message (
                 session_id TEXT NOT NULL,
                 seq INTEGER NOT NULL,
                 type TEXT NOT NULL,
                 text TEXT
             );",
        )?;
        let _ = tx.commit()?;
    }
    let artifacts = FilesystemArtifactStore::open(
        tmp.join("artifacts"),
        b"recall-test-key".to_vec(),
        Box::new(FixedClock(1_700_000_000_000)),
    )?;
    Ok((store, artifacts))
}

#[test]
fn child_subagent_sessions_are_excluded_from_cross_session_recall() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("workspace");
    fs::create_dir_all(&ws)?;
    let ws_str = fs::canonicalize(&ws)?
        .to_str()
        .ok_or("non-utf8 workspace")?
        .to_owned();

    let (mut store, artifacts) = setup_store(tmp.path())?;
    let clock = FixedClock(1_700_000_000_000);
    let ids = SeqIds::default();
    let authorities = DeterministicAuthorities::new(&clock, &ids);
    let project = ProjectId::new("proj_recall").ok_or("project id")?;
    let mut projector = SessionListProjector;

    let root_seed = SessionSeed::new(
        project.clone(),
        &ws_str,
        "Root discussion about SUBAGENT_LEAK_GUARD_42",
    )?;
    let root = create_session(&mut store, &authorities, &root_seed, &mut [&mut projector])?;

    let child_seed = SessionSeed::new(
        project,
        &ws_str,
        "Child subagent private note SUBAGENT_LEAK_GUARD_42",
    )?
    .with_parent(root.session.clone());
    let child = create_session(&mut store, &authorities, &child_seed, &mut [&mut projector])?;

    let result = search_sessions(
        &mut store,
        &artifacts,
        &ws,
        "SUBAGENT_LEAK_GUARD_42",
        None,
        SessionRecallBudget {
            initial_hits: 0,
            initial_bytes: 0,
            deadline_exceeded: &|| false,
        },
    )?;

    assert_eq!(result.hits.len(), 1);
    assert_eq!(result.hits[0].session_id, root.session.as_str());
    assert!(result
        .hits
        .iter()
        .all(|hit| hit.session_id != child.session.as_str()));
    Ok(())
}

#[test]
fn oversized_user_rows_and_deadline_report_truncated_and_skipped_sources() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("workspace");
    fs::create_dir_all(&ws)?;
    let ws_str = fs::canonicalize(&ws)?
        .to_str()
        .ok_or("non-utf8 workspace")?
        .to_owned();

    let (mut store, artifacts) = setup_store(tmp.path())?;
    let clock = FixedClock(1_700_000_000_100);
    let ids = SeqIds::default();
    let authorities = DeterministicAuthorities::new(&clock, &ids);
    let project = ProjectId::new("proj_trunc").ok_or("project id")?;
    let mut projector = SessionListProjector;

    let seed = SessionSeed::new(project, &ws_str, "Regular session title")?;
    let created = create_session(&mut store, &authorities, &seed, &mut [&mut projector])?;

    let huge = format!("{} HIDDEN_OVERSIZED_TOKEN", "x".repeat(40 * 1024));
    {
        let tx = store.governed_transaction()?;
        tx.execute(
            "INSERT INTO session_message (session_id, seq, type, text) VALUES (?1, 1, 'user', ?2)",
            (created.session.as_str(), huge.as_str()),
        )?;
        let _ = tx.commit()?;
    }

    let oversized_res = search_sessions(
        &mut store,
        &artifacts,
        &ws,
        "HIDDEN_OVERSIZED_TOKEN",
        None,
        SessionRecallBudget {
            initial_hits: 0,
            initial_bytes: 0,
            deadline_exceeded: &|| false,
        },
    )?;
    assert!(oversized_res.hits.is_empty());
    assert!(oversized_res.truncated);
    assert!(oversized_res.skipped_sources >= 1);

    let deadline_res = search_sessions(
        &mut store,
        &artifacts,
        &ws,
        "Regular",
        None,
        SessionRecallBudget {
            initial_hits: 0,
            initial_bytes: 0,
            deadline_exceeded: &|| true,
        },
    )?;
    assert!(deadline_res.hits.is_empty());
    assert!(deadline_res.truncated);
    assert!(deadline_res.skipped_sources >= 1);
    Ok(())
}

#[test]
fn windows_verbatim_prefix_normalizes_for_session_location_lookup() -> TestResult {
    let drive_letter = 'C';
    let verbatim = format!(r"\\?\{drive_letter}:\work\repo");
    let persisted_raw = format!("{drive_letter}:/work/repo");
    let stripped = strip_windows_verbatim_prefix(&verbatim);
    let loc = LocationRef::on(Platform::Windows, stripped.as_ref(), None)?;
    let persisted = LocationRef::on(Platform::Windows, &persisted_raw, None)?;
    assert_eq!(loc.directory(), persisted.directory());
    assert_eq!(
        windows_comparison_key(&verbatim),
        windows_comparison_key(stripped.as_ref())
    );
    Ok(())
}
