//! Bounded read of immutable history-fork ancestry, shared by Session readers.
use grapt_types::{ForkBoundary, MessageId, SessionId};
use rusqlite::Statement;
use serde_json::Value;

pub const SQL: &str = "SELECT CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
    CASE WHEN length(CAST(data AS BLOB)) <= 16384 THEN data END
    FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
    AND type >= 'session.forked.' AND type < 'session.forked/' ORDER BY +seq LIMIT 2";
/// A deleted parent no longer holds the boundary row itself; its tombstone past
/// that sequence proves the row existed.
pub const BOUNDARY_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND seq = ?2)
    OR EXISTS (SELECT 1 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
      AND type = 'session.deleted.2' AND seq > ?2)";

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("{0}")]
    Store(#[from] rusqlite::Error),
    #[error("{0}")]
    Corrupt(#[from] ForkDataError),
}

#[derive(Debug, thiserror::Error)]
pub enum ForkDataError {
    #[error("history fork JSON: {0}")]
    Json(#[source] serde_json::Error),
    #[error("history fork sessionID invalid")]
    InvalidSession(#[source] grapt_types::IdError),
    #[error("history fork parentID invalid")]
    InvalidParent(#[source] grapt_types::IdError),
    #[error("history fork from is not a message")]
    InvalidFromId(#[source] grapt_types::IdError),
    #[error("{0}")]
    Boundary(#[source] grapt_types::ForkBoundaryError),
    #[error("history fork type exceeds 128 bytes")]
    TypeBound,
    #[error("unsupported history fork version")]
    UnsupportedVersion,
    #[error("history fork exceeds 16 KiB")]
    DataBound,
    #[error("history fork is not an object")]
    InvalidObject,
    #[error("history fork contains an unknown field")]
    UnknownField,
    #[error("history fork sessionID absent")]
    MissingSession,
    #[error("history fork session differs from aggregate")]
    WrongSession,
    #[error("history fork parentID absent")]
    MissingParent,
    #[error("history fork parentSeq is not an integer")]
    InvalidParentSequence,
    #[error("history fork parent boundary is missing")]
    MissingParentBoundary,
    #[error("history fork from is not a message")]
    InvalidFrom,
    #[error("repeated history fork")]
    Duplicate,
}

pub fn read(
    statement: &mut Statement<'_>,
    boundary_statement: &mut Statement<'_>,
    session: &SessionId,
) -> Result<Option<ForkBoundary>, ReadError> {
    let mut rows = statement.query([session.as_str()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let kind: Option<String> = row.get(0)?;
    let kind = kind.ok_or(ForkDataError::TypeBound)?;
    let raw: Option<String> = row.get(1)?;
    if kind != "session.forked.2" {
        return Err(ForkDataError::UnsupportedVersion.into());
    }
    let value: Value =
        serde_json::from_str(&raw.ok_or(ForkDataError::DataBound)?).map_err(ForkDataError::Json)?;
    let object = value.as_object().ok_or(ForkDataError::InvalidObject)?;
    if object
        .keys()
        .any(|key| !["sessionID", "parentID", "parentSeq", "from"].contains(&key.as_str()))
    {
        return Err(ForkDataError::UnknownField.into());
    }
    let child: SessionId = object
        .get("sessionID")
        .and_then(Value::as_str)
        .ok_or(ForkDataError::MissingSession)?
        .parse()
        .map_err(ForkDataError::InvalidSession)?;
    if &child != session {
        return Err(ForkDataError::WrongSession.into());
    }
    let parent: SessionId = object
        .get("parentID")
        .and_then(Value::as_str)
        .ok_or(ForkDataError::MissingParent)?
        .parse()
        .map_err(ForkDataError::InvalidParent)?;
    let seq = object
        .get("parentSeq")
        .and_then(Value::as_i64)
        .ok_or(ForkDataError::InvalidParentSequence)?;
    let boundary =
        ForkBoundary::from_raw_parent_seq(child, parent, seq).map_err(ForkDataError::Boundary)?;
    if seq >= 0 {
        let exists: bool = boundary_statement
            .query_row(rusqlite::params![boundary.parent().as_str(), seq], |row| {
                row.get(0)
            })?;
        if !exists {
            return Err(ForkDataError::MissingParentBoundary.into());
        }
    }
    if let Some(from) = object.get("from") {
        from.as_str()
            .ok_or(ForkDataError::InvalidFrom)?
            .parse::<MessageId>()
            .map_err(ForkDataError::InvalidFromId)?;
    }
    if rows.next()?.is_some() {
        return Err(ForkDataError::Duplicate.into());
    }
    Ok(Some(boundary))
}
