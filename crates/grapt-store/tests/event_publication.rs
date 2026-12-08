use grapt_store::event_publication::{assistant_opening, PublicationReadError};
use grapt_store::EventStore;
use grapt_types::{SessionId, StepNumber};
use std::error::Error;

fn openings(
    directory: &tempfile::TempDir,
    session: &SessionId,
    second: &str,
) -> Result<(EventStore, rusqlite::Connection), Box<dyn Error>> {
    let path = directory.path().join("events.db");
    let store = EventStore::open(&path, "test")?;
    let raw = rusqlite::Connection::open(&path)?;
    raw.execute(
        "INSERT INTO event_sequence (aggregate_family, aggregate_id, seq) VALUES ('session', ?1, 1)",
        [session.as_str()],
    )?;
    raw.execute(
        "INSERT INTO event (id, aggregate_family, aggregate_id, seq, created, type, data, writer_epoch)
         VALUES ('evt_first', 'session', ?1, 0, 1, 'session.assistant-message.opened.1', '{\"step\":1}', 1),
                ('evt_second', 'session', ?1, 1, 1, 'session.assistant-message.opened.2', ?2, 1)",
        (session.as_str(), second),
    )?;
    Ok((store, raw))
}

#[test]
fn malformed_assistant_opening_distinguishes_the_transfer_limit() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let session: SessionId = "ses_malformed".parse()?;
    let step = StepNumber::new(1).ok_or("valid step")?;
    let mut data = format!("[{}é", " ".repeat(4093));
    assert_eq!(data.len(), 4096);
    let (store, raw) = openings(&directory, &session, &data)?;

    let error = assistant_opening(&store, &session, step)
        .err()
        .ok_or("malformed opening was accepted")?;
    assert!(matches!(
        error,
        PublicationReadError::InvalidAssistantOpeningJson(_)
    ));
    assert_eq!(error.to_string(), "malformed JSON");
    assert!(error
        .source()
        .is_some_and(|source| source.is::<serde_json::Error>()));

    data.push(' ');
    assert_eq!(data.len(), 4097);
    raw.execute(
        "UPDATE event SET data = ?1 WHERE id = 'evt_second'",
        [&data],
    )?;

    let error = assistant_opening(&store, &session, step)
        .err()
        .ok_or("over-limit opening was accepted")?;
    assert_eq!(error.to_string(), "malformed JSON");
    assert!(matches!(
        error,
        PublicationReadError::AssistantOpeningTooLarge
    ));
    assert!(error.source().is_none());
    Ok(())
}

#[test]
fn valid_assistant_opening_over_the_transfer_limit_keeps_the_sqlite_column_label(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let session: SessionId = "ses_bounded".parse()?;
    let step = StepNumber::new(2).ok_or("valid step")?;
    let data = format!(r#"{{"step":2,"padding":"{}é"}}"#, "x".repeat(4072));
    assert_eq!(data.len(), 4097);
    let (store, _) = openings(&directory, &session, &data)?;
    let error = assistant_opening(&store, &session, step)
        .err()
        .ok_or("over-limit opening was accepted")?;
    assert!(matches!(
        error,
        PublicationReadError::InvalidRow(rusqlite::Error::InvalidColumnType(
            3,
            _,
            rusqlite::types::Type::Null
        ))
    ));
    assert_eq!(
        error.to_string(),
        "Invalid column type Null at index: 3, name: CASE WHEN length(CAST(data AS BLOB)) <= 4096 THEN data END"
    );
    Ok(())
}
