#[derive(Debug, thiserror::Error)]
pub(super) enum ListProjectionError {
    #[error("sessionID: {0}")]
    SessionId(#[source] grapt_types::IdError),
    #[error("session.created parentID: {0}")]
    CreateParentId(#[source] grapt_types::IdError),
    #[error("session.forked parentID: {0}")]
    ForkParentId(#[source] grapt_types::IdError),
    #[error("read session.forked parent: {0}")]
    ReadParent(#[source] rusqlite::Error),
    #[error("{0} is missing or not a string")]
    MissingString(String),
    #[error("{0} is present but not a string")]
    InvalidString(String),
    #[error("{0} is negative")]
    Negative(String),
    #[error("{0} is empty")]
    Empty(String),
    #[error("{0}")]
    Deletion(#[from] crate::deletion::DeletionError),
    #[error("{0}")]
    Location(#[from] grapt_types::LocationRefError),
    #[error("{0}")]
    InvalidField(&'static str),
    #[error("{0}")]
    WrongIdentity(&'static str),

    #[error("project {kind}: {source}")]
    Sqlite {
        kind: String,
        #[source]
        source: rusqlite::Error,
    },
    #[error("{kind} affected {changed} session-list rows for {session}; expected exactly one")]
    RowCount {
        kind: String,
        changed: usize,
        session: SessionId,
    },
    #[error("session.forked parent {0} is absent")]
    AbsentParent(SessionId),
}

use super::request::NonNegativeMs;
use grapt_store::session_list::SESSION_LIST_PROJECTION;
use grapt_store::{DecodedEvent, ProjectionId, Projector, ProjectorError};
use grapt_types::{LocationRef, ProjectId, SessionId, WorkspaceId};
use rusqlite::OptionalExtension;
use serde_json::Value;

#[derive(Debug, Default)]
pub struct SessionListProjector;

impl SessionListProjector {
    fn project_event(
        tx: &rusqlite::Transaction<'_>,
        event: &DecodedEvent,
    ) -> Result<(), ListProjectionError> {
        match (event.kind_name(), event.kind_version().value()) {
            ("session.created", 1) => insert_created(tx, event),
            ("session.moved", 1) => move_session(tx, event),
            ("session.renamed", 1) => {
                let title = string(&event.data, "title")?;
                update_time_and_title(tx, event, Some(title))
            }
            ("session.agent.selected", 1)
            | ("session.preset.selected", 1)
            | ("session.model.selected", 1)
            | ("session.revert.staged", 1)
            | ("session.revert.cleared", 1)
            | ("session.revert.committed", 1) => update_time_and_title(tx, event, None),
            ("session.forked", 2) => insert_fork(tx, event),
            ("session.deleted", 1 | 2) => delete_session(tx, event),
            ("session.usage.recorded", 1) => Ok(()),
            _ => Ok(()),
        }
    }
}

impl Projector for SessionListProjector {
    fn projection(&self) -> ProjectionId {
        SESSION_LIST_PROJECTION
    }

    fn project(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        event: &DecodedEvent,
    ) -> Result<(), ProjectorError> {
        Self::project_event(tx, event).map_err(ListProjectionError::into_projector_error)
    }
}

impl ListProjectionError {
    fn into_projector_error(self) -> ProjectorError {
        use crate::store::sqlite_error_context;
        use grapt_store::sqlite_storage_failure;

        match self {
            Self::Sqlite { kind, source } if sqlite_storage_failure(&source) => {
                ProjectorError::Storage(sqlite_error_context(source, &format!("project {kind}")))
            }
            Self::ReadParent(source) if sqlite_storage_failure(&source) => {
                ProjectorError::Storage(sqlite_error_context(source, "read session.forked parent"))
            }
            Self::Sqlite { .. }
            | Self::ReadParent(_)
            | Self::SessionId(_)
            | Self::CreateParentId(_)
            | Self::ForkParentId(_)
            | Self::MissingString(_)
            | Self::InvalidString(_)
            | Self::Negative(_)
            | Self::Empty(_)
            | Self::Deletion(_)
            | Self::Location(_)
            | Self::InvalidField(_)
            | Self::WrongIdentity(_)
            | Self::RowCount { .. }
            | Self::AbsentParent(_) => ProjectorError::Fact(Box::new(self)),
        }
    }
}

fn insert_created(
    tx: &rusqlite::Transaction<'_>,
    event: &DecodedEvent,
) -> Result<(), ListProjectionError> {
    let info = event.data.get("info").and_then(Value::as_object).ok_or(
        ListProjectionError::InvalidField("session.created info is missing or not an object"),
    )?;
    let session = session(&event.data)?;
    if session != event.aggregate_id {
        return Err(ListProjectionError::WrongIdentity(
            "session.created payload identity differs from aggregate",
        ));
    }
    let project = object_string(info, "projectID")?;
    ProjectId::new(project.clone()).ok_or(ListProjectionError::InvalidField(
        "session.created projectID is empty",
    ))?;
    let workspace = object_optional_string(info, "workspaceID")?;
    let workspace_id = validate_workspace(workspace.as_deref(), "session.created workspaceID")?;
    let parent = object_optional_string(info, "parentID")?;
    if let Some(parent) = &parent {
        parent
            .parse::<SessionId>()
            .map_err(ListProjectionError::CreateParentId)?;
    }
    let directory = object_string(info, "directory")?;
    LocationRef::durable(&directory, workspace_id.clone())?;
    let title = object_string(info, "title")?;
    let updated = info
        .get("time")
        .and_then(|value| value.get("updated"))
        .and_then(Value::as_i64)
        .ok_or(ListProjectionError::InvalidField(
            "session.created info.time.updated is missing or not an integer",
        ))?;
    nonnegative(updated, "session.created info.time.updated")?;
    // A forked session's `session.created.1` at seq 1 carries its validated
    // child placement (which may differ from the parent row inserted at seq 0
    // by `session.forked.2`). Update placement while keeping the fork title.
    if event.seq.value() == 1 && is_fork_seed(tx, &session)? {
        let changed = tx
            .execute(
                "UPDATE session_list_projection
                 SET directory = ?2, workspace_id = ?3, provenance_kind = 'rust-event',
                     provenance_digest = ?4, cutover_seq = -1
                 WHERE session_id = ?1",
                rusqlite::params![session.as_str(), directory, workspace, event.canonical_hash],
            )
            .map_err(|error| ListProjectionError::Sqlite {
                kind: "session.created".to_owned(),
                source: error,
            })?;
        return exactly_one(changed, "session.created", &session);
    }
    tx.execute(
        "INSERT INTO session_list_projection
            (session_id, project_id, workspace_id, parent_id, directory, title, updated_ms,
             provenance_kind, provenance_digest, cutover_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'rust-event', ?8, -1)",
        rusqlite::params![
            session.as_str(),
            project,
            workspace,
            parent,
            directory,
            title,
            updated,
            event.canonical_hash
        ],
    )
    .map_err(|error| ListProjectionError::Sqlite {
        kind: "session.created".to_owned(),
        source: error,
    })?;
    Ok(())
}

fn is_fork_seed(
    tx: &rusqlite::Transaction<'_>,
    session: &SessionId,
) -> Result<bool, ListProjectionError> {
    let first: Option<String> = tx
        .query_row(
            "SELECT type FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND seq = 0",
            [session.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| ListProjectionError::Sqlite {
            kind: "session.created".to_owned(),
            source: error,
        })?;
    Ok(first.as_deref() == Some("session.forked.2"))
}

fn move_session(
    tx: &rusqlite::Transaction<'_>,
    event: &DecodedEvent,
) -> Result<(), ListProjectionError> {
    nonnegative(event.created_ms, "session.moved created")?;
    let session = session(&event.data)?;
    let location = event
        .data
        .get("location")
        .and_then(Value::as_object)
        .ok_or(ListProjectionError::InvalidField(
            "session.moved location is missing or not an object",
        ))?;
    let directory = object_string(location, "directory")?;
    let workspace = object_optional_string(location, "workspaceID")?;
    let workspace_id = validate_workspace(workspace.as_deref(), "session.moved workspaceID")?;
    LocationRef::durable(&directory, workspace_id.clone())?;
    let project = optional_string(&event.data, "projectID")?;
    if let Some(project) = &project {
        ProjectId::new(project.clone()).ok_or(ListProjectionError::InvalidField(
            "session.moved projectID is empty",
        ))?;
    }
    let changed = if let Some(project) = project {
        tx.execute(
            "UPDATE session_list_projection
             SET directory = ?2, workspace_id = ?3, project_id = ?4,
                 updated_ms = ?5, provenance_kind = 'rust-event',
                 provenance_digest = ?6, cutover_seq = -1
             WHERE session_id = ?1",
            rusqlite::params![
                session.as_str(),
                directory,
                workspace,
                project,
                event.created_ms,
                event.canonical_hash
            ],
        )
    } else {
        tx.execute(
            "UPDATE session_list_projection
             SET directory = ?2, workspace_id = ?3, updated_ms = ?4,
                 provenance_kind = 'rust-event', provenance_digest = ?5, cutover_seq = -1
             WHERE session_id = ?1",
            rusqlite::params![
                session.as_str(),
                directory,
                workspace,
                event.created_ms,
                event.canonical_hash
            ],
        )
    }
    .map_err(|error| ListProjectionError::Sqlite {
        kind: "session.moved".to_owned(),
        source: error,
    })?;
    exactly_one(changed, "session.moved", &session)
}

fn update_time_and_title(
    tx: &rusqlite::Transaction<'_>,
    event: &DecodedEvent,
    title: Option<String>,
) -> Result<(), ListProjectionError> {
    nonnegative(event.created_ms, event.kind_name())?;
    let session = session(&event.data)?;
    let changed = if let Some(title) = title {
        tx.execute(
            "UPDATE session_list_projection
             SET title = ?2, updated_ms = ?3, provenance_kind = 'rust-event',
                 provenance_digest = ?4, cutover_seq = -1
             WHERE session_id = ?1",
            rusqlite::params![
                session.as_str(),
                title,
                event.created_ms,
                event.canonical_hash
            ],
        )
    } else {
        tx.execute(
            "UPDATE session_list_projection
             SET updated_ms = ?2, provenance_kind = 'rust-event',
                 provenance_digest = ?3, cutover_seq = -1
             WHERE session_id = ?1",
            rusqlite::params![session.as_str(), event.created_ms, event.canonical_hash],
        )
    }
    .map_err(|error| ListProjectionError::Sqlite {
        kind: event.kind_name().to_owned(),
        source: error,
    })?;
    exactly_one(changed, event.kind_name(), &session)
}

fn insert_fork(
    tx: &rusqlite::Transaction<'_>,
    event: &DecodedEvent,
) -> Result<(), ListProjectionError> {
    nonnegative(event.created_ms, "session.forked created")?;
    let session = session(&event.data)?;
    let parent_raw = string(&event.data, "parentID")?;
    let parent = parent_raw
        .parse::<SessionId>()
        .map_err(ListProjectionError::ForkParentId)?;
    let inherited: Option<(String, Option<String>, String, String)> = tx
        .query_row(
            "SELECT project_id, workspace_id, directory, title
             FROM session_list_projection WHERE session_id = ?1",
            [parent.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(ListProjectionError::ReadParent)?;
    let (project, workspace, directory, title) =
        inherited.ok_or_else(|| ListProjectionError::AbsentParent(parent.clone()))?;
    tx.execute(
        "INSERT INTO session_list_projection
            (session_id, project_id, workspace_id, parent_id, directory, title, updated_ms,
             provenance_kind, provenance_digest, cutover_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'rust-event', ?8, -1)",
        rusqlite::params![
            session.as_str(),
            project,
            workspace,
            parent.as_str(),
            directory,
            fork_title(&title),
            event.created_ms,
            event.canonical_hash
        ],
    )
    .map_err(|error| ListProjectionError::Sqlite {
        kind: "session.forked".to_owned(),
        source: error,
    })?;
    Ok(())
}

fn delete_session(
    tx: &rusqlite::Transaction<'_>,
    event: &DecodedEvent,
) -> Result<(), ListProjectionError> {
    let session = if event.kind_version().value() == 1 {
        crate::deletion::decode_v1(&event.data)?
    } else {
        session(&event.data)?
    };
    if session != event.aggregate_id {
        return Err(ListProjectionError::WrongIdentity(
            "session.deleted payload identity differs from aggregate",
        ));
    }
    let changed = tx
        .execute(
            "DELETE FROM session_list_projection WHERE session_id = ?1",
            [session.as_str()],
        )
        .map_err(|error| ListProjectionError::Sqlite {
            kind: "session.deleted".to_owned(),
            source: error,
        })?;
    exactly_one(changed, "session.deleted", &session)
}

fn exactly_one(changed: usize, kind: &str, session: &SessionId) -> Result<(), ListProjectionError> {
    if changed == 1 {
        Ok(())
    } else {
        Err(ListProjectionError::RowCount {
            kind: kind.to_owned(),
            changed,
            session: session.clone(),
        })
    }
}

fn fork_title(title: &str) -> String {
    let suffix = title.strip_suffix(')');
    if let Some((base, number)) = suffix.and_then(|value| value.rsplit_once(" (fork #")) {
        if let Ok(number) = number.parse::<u64>() {
            return format!("{base} (fork #{})", number.saturating_add(1));
        }
    }
    format!("{title} (fork #1)")
}

fn session(data: &Value) -> Result<SessionId, ListProjectionError> {
    string(data, "sessionID")?
        .parse()
        .map_err(ListProjectionError::SessionId)
}

fn string(data: &Value, field: &'static str) -> Result<String, ListProjectionError> {
    data.get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ListProjectionError::MissingString(field.to_owned()))
}

fn optional_string(
    data: &Value,
    field: &'static str,
) -> Result<Option<String>, ListProjectionError> {
    match data.get(field) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ListProjectionError::InvalidString(field.to_owned())),
    }
}

fn object_string(
    data: &serde_json::Map<String, Value>,
    field: &'static str,
) -> Result<String, ListProjectionError> {
    data.get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ListProjectionError::MissingString(field.to_owned()))
}

fn object_optional_string(
    data: &serde_json::Map<String, Value>,
    field: &'static str,
) -> Result<Option<String>, ListProjectionError> {
    match data.get(field) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ListProjectionError::InvalidString(field.to_owned())),
    }
}

fn nonnegative(value: i64, field: &str) -> Result<NonNegativeMs, ListProjectionError> {
    NonNegativeMs::new(value).ok_or_else(|| ListProjectionError::Negative(field.to_owned()))
}

fn validate_workspace(
    raw: Option<&str>,
    field: &str,
) -> Result<Option<WorkspaceId>, ListProjectionError> {
    raw.map(|value| {
        WorkspaceId::new(value.to_owned())
            .ok_or_else(|| ListProjectionError::Empty(field.to_owned()))
    })
    .transpose()
}
