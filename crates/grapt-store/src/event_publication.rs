//! Bounded committed facts used by live event publishers.
//!
//! These reads preserve raw storage values for the caller's strict domain decoder.
use crate::EventStore;
use grapt_types::{EventId, FormId, SessionId, StepNumber, ToolCallId};

#[derive(Debug, thiserror::Error)]
pub enum PublicationReadError {
    #[error("{0}")]
    Sqlite(#[source] rusqlite::Error),
    #[error("{0}")]
    InvalidRow(#[source] rusqlite::Error),
    #[error("{0}")]
    MissingFact(#[source] rusqlite::Error),
    #[error("{0}")]
    SequenceRange(#[from] std::num::TryFromIntError),
    #[error("{0}")]
    InvalidEventIdentity(#[from] grapt_types::IdError),
    #[error("Step has no committed assistant opening")]
    MissingAssistantOpening,
    #[error("Step has multiple assistant openings")]
    DuplicateAssistantOpening,
    #[error("malformed JSON")]
    InvalidAssistantOpeningJson(#[source] Option<serde_json::Error>),
    #[error("tool commit is missing")]
    MissingToolCommit,
    #[error("tool commit has invalid time or duplicate identity")]
    DuplicateToolCommit,
    #[error("tool commit has invalid time or duplicate identity")]
    NegativeToolCommitTime,
}

impl From<rusqlite::Error> for PublicationReadError {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::Error;
        if matches!(&error, Error::QueryReturnedNoRows) {
            return Self::MissingFact(error);
        }
        if matches!(
            &error,
            Error::InvalidColumnType(..)
                | Error::FromSqlConversionFailure(..)
                | Error::IntegralValueOutOfRange(..)
                | Error::Utf8Error(..)
        ) {
            return Self::InvalidRow(error);
        }
        Self::Sqlite(error)
    }
}

impl From<PublicationReadError> for String {
    fn from(error: PublicationReadError) -> Self {
        error.to_string()
    }
}

/// The bounded input fact at one durable session position.
#[derive(Debug)]
pub struct InputFact {
    pub id: String,
    pub kind: String,
    pub created: i64,
    pub data: String,
}

pub fn input_fact(
    store: &EventStore,
    session: &SessionId,
    seq: u64,
) -> Result<InputFact, PublicationReadError> {
    let stored_seq = i64::try_from(seq)?;
    Ok(store.connection().query_row(
        "SELECT CASE WHEN length(CAST(id AS BLOB)) <= 256 THEN id END,
                CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
                created, CASE WHEN length(CAST(data AS BLOB)) <= 1048576 THEN data END
         FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND seq = ?2",
        (session.as_str(), stored_seq),
        |row| {
            Ok(InputFact {
                id: row.get(0)?,
                kind: row.get(1)?,
                created: row.get(2)?,
                data: row.get(3)?,
            })
        },
    )?)
}

/// Missing is legal when a configured permission emits no new ask.
pub fn input_sequence(
    store: &EventStore,
    session: &SessionId,
    event: &EventId,
) -> Result<Option<i64>, rusqlite::Error> {
    store.connection().query_row(
        "SELECT (SELECT seq FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND id = ?2)",
        (session.as_str(), event.as_str()), |row| row.get(0),
    )
}

/// A bounded global form fact, before domain and wire decoding.
#[derive(Debug)]
pub struct FormFact {
    pub seq: i64,
    pub created: i64,
    pub kind: String,
    pub data: String,
}

pub fn form_fact(
    store: &EventStore,
    form: &FormId,
    event: &EventId,
) -> Result<FormFact, PublicationReadError> {
    Ok(store.connection().query_row(
        "SELECT seq, created, CASE WHEN length(type) <= 128 THEN type END,
            CASE WHEN length(CAST(data AS BLOB)) <= 262144 THEN data END
         FROM event WHERE aggregate_family='form' AND aggregate_id=?1 AND id=?2",
        (form.as_str(), event.as_str()),
        |row| {
            Ok(FormFact {
                seq: row.get(0)?,
                created: row.get(1)?,
                kind: row.get(2)?,
                data: row.get(3)?,
            })
        },
    )?)
}

/// One assistant opening, with the original duplicate and missing-row refusals.
#[derive(Debug)]
pub struct AssistantOpening {
    pub id: String,
    pub created: i64,
    pub seq: i64,
    pub data: String,
    pub kind: String,
}

pub fn assistant_opening(
    store: &EventStore,
    session: &SessionId,
    step: StepNumber,
) -> Result<AssistantOpening, PublicationReadError> {
    // Match SQLite's JSON5/JSONB input support. Surface malformed rows in
    // sequence order while leaving the payload transfer subject to its bound.
    let mut statement = store.connection().prepare(
        "SELECT CASE WHEN length(CAST(id AS BLOB)) <= 256 THEN id END,
            created, seq, CASE WHEN length(CAST(data AS BLOB)) <= 4096 THEN data END, type,
            json_valid(data, 10)
         FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND type IN ('session.assistant-message.opened.1', 'session.assistant-message.opened.2')
           AND CASE WHEN json_valid(data, 10) THEN json_extract(data, '$.step') = ?2 ELSE 1 END
         ORDER BY seq LIMIT 2",
    )?;
    let mut rows = statement.query((session.as_str(), i64::from(step.value())))?;
    let row = rows
        .next()?
        .ok_or(PublicationReadError::MissingAssistantOpening)?;
    check_opening_json(row)?;
    let opening = AssistantOpening {
        id: row.get(0)?,
        created: row.get(1)?,
        seq: row.get(2)?,
        data: row.get(3)?,
        kind: row.get(4)?,
    };
    if let Some(row) = rows.next()? {
        check_opening_json(row)?;
        return Err(PublicationReadError::DuplicateAssistantOpening);
    }
    Ok(opening)
}

fn check_opening_json(row: &rusqlite::Row<'_>) -> Result<(), PublicationReadError> {
    if row.get(5)? {
        return Ok(());
    }
    use rusqlite::types::ValueRef;
    let cause = match row.get_ref(3)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            serde_json::from_slice::<serde_json::Value>(bytes).err()
        }
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => None,
    };
    Err(PublicationReadError::InvalidAssistantOpeningJson(cause))
}

/// A tool's unique committed event identity and position.
#[derive(Debug)]
pub struct ToolPosition {
    pub event: EventId,
    pub seq: u64,
    pub created_ms: i64,
}

pub fn tool_position(
    store: &EventStore,
    session: &SessionId,
    call: &ToolCallId,
    kind: &str,
    second_kind: Option<&str>,
    path: &str,
) -> Result<ToolPosition, PublicationReadError> {
    let terminal = crate::stored_terminal::bounded_column("data");
    let mut statement = store.connection().prepare(&format!(
        "SELECT CASE WHEN length(id) <= 256 THEN id ELSE NULL END, seq, created,
                CASE WHEN type = 'session.tool.terminal.1' THEN {terminal} END FROM event WHERE aggregate_family = 'session'
             AND aggregate_id = ?1 AND type IN (?2, ?3) AND json_valid(data) AND json_extract(data, ?4) = ?5 ORDER BY seq"
    ))?;
    let mut rows = statement.query((session.as_str(), kind, second_kind, path, call.as_str()))?;
    // A terminal row the decoder refuses is no commit of this call: it is
    // neither the position nor a duplicate of it.
    let mut found = None;
    while let Some(row) = rows.next()? {
        let terminal = crate::stored_terminal::classify_optional(row, 3)?;
        if matches!(
            terminal,
            Some(crate::event::session_tool_terminal::StoredTerminal::Unreadable { .. })
        ) {
            continue;
        }
        if found.is_some() {
            return Err(PublicationReadError::DuplicateToolCommit);
        }
        let id: String = row.get(0)?;
        let seq: i64 = row.get(1)?;
        let created: i64 = row.get(2)?;
        found = Some((id, seq, created));
    }
    let (id, seq, created) = found.ok_or(PublicationReadError::MissingToolCommit)?;
    if created < 0 {
        return Err(PublicationReadError::NegativeToolCommitTime);
    }
    Ok(ToolPosition {
        event: id.parse()?,
        seq: u64::try_from(seq)?,
        created_ms: created,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn malformed_assistant_opening_keeps_its_parse_cause() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("events.db");
        let store = EventStore::open(&path, "test")?;
        let raw = rusqlite::Connection::open(&path)?;
        let session: SessionId = "ses_malformed".parse()?;
        raw.execute_batch(
            "INSERT INTO event_sequence (aggregate_family, aggregate_id, seq)
             VALUES ('session', 'ses_malformed', 1);
             INSERT INTO event (id, aggregate_family, aggregate_id, seq, created, type, data, writer_epoch)
             VALUES ('evt_valid', 'session', 'ses_malformed', 0, 1, 'session.assistant-message.opened.1', '{\"step\":1}', 1),
                    ('evt_bad', 'session', 'ses_malformed', 1, 1, 'session.assistant-message.opened.2', '{\"step\":', 1);",
        )?;
        let step = StepNumber::new(1).ok_or("valid step")?;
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
        Ok(())
    }
}
