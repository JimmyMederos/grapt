//! An election joined to other work commits with it or not at all, work
//! that ends the transaction itself gets an unknown outcome, never a refusal,
//! and a reclaim adopts only the state its check read.

use grapt_store::{AggregateId, EventStore, WriteError};
use grapt_types::SessionId;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn elected_rows(store: &EventStore) -> Result<i64, rusqlite::Error> {
    store
        .connection()
        .query_row("SELECT COUNT(*) FROM aggregate_writer", [], |row| {
            row.get(0)
        })
}

fn session() -> Result<AggregateId, Box<dyn std::error::Error>> {
    let session: SessionId = "ses_joined_election".parse()?;
    Ok(AggregateId::Session(session))
}

#[test]
fn a_refusal_from_the_joined_work_rolls_the_election_back() -> TestResult {
    let mut store = EventStore::open_in_memory()?;
    let aggregate = session()?;
    let refused = store.elect_writer_with(&aggregate, |_, _| Err::<(), _>("refused"))?;
    assert_eq!(refused.err(), Some("refused"));
    assert_eq!(elected_rows(&store)?, 0, "a refused election left its row");
    assert!(
        store.fencing_token(&aggregate).is_err(),
        "a refused election left an epoch"
    );
    Ok(())
}

#[test]
fn work_that_ends_the_transaction_is_an_unknown_outcome_not_a_refusal() -> TestResult {
    let mut store = EventStore::open_in_memory()?;
    let aggregate = session()?;
    let answer = store.elect_writer_with(&aggregate, |tx, _| {
        tx.execute_batch("COMMIT")
            .map_err(|error| error.to_string())?;
        Err::<(), _>("refused after its own COMMIT".to_owned())
    });
    assert!(
        matches!(answer, Err(WriteError::ElectionOutcomeUnknown)),
        "an ended transaction was answered as {answer:?}"
    );
    assert_eq!(
        elected_rows(&store)?,
        1,
        "the work's COMMIT carried the election"
    );
    assert!(
        store
            .reclaim_held_writer_if(&aggregate, |_| Some(()))?
            .is_some(),
        "the committed election could not be reclaimed"
    );
    assert!(store.fencing_token(&aggregate).is_ok());
    Ok(())
}

#[test]
fn no_commit_lands_between_a_reclaim_check_and_its_adoption() -> TestResult {
    let dir = std::env::temp_dir().join(format!("grapt-store-reclaim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let db = dir.join("reclaim.db");
    let mut store = EventStore::open(&db, "rightful")?;
    let aggregate = session()?;
    store.elect_writer(&aggregate)?;
    let other = rusqlite::Connection::open(&db)?;
    other.busy_timeout(std::time::Duration::ZERO)?;

    // A terminal another connection tries to commit while the check reads.
    let reclaimed = store.reclaim_held_writer_if(&aggregate, |_| {
        Some(other.execute_batch("BEGIN IMMEDIATE; COMMIT;").is_err())
    })?;
    let (_, interleaved_refused) = reclaimed.ok_or("the held writer was not reclaimed")?;
    assert!(
        interleaved_refused,
        "a commit landed between the reclaim check and its adoption"
    );
    drop(other);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
