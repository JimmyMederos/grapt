//! Durable observations of native processes; tool-call settlements stay unchanged.
#[derive(Debug, thiserror::Error)]
pub enum TerminalError {
    #[error("{0}")]
    Write(#[from] grapt_store::WriteError),
    #[error("{0}")]
    Session(#[from] crate::SessionStoreError),
    #[error("{0}")]
    Identity(#[from] grapt_types::IdError),
    #[error("{0}")]
    Payload(#[from] grapt_store::event::session_tool_terminal::PayloadError),
    #[error("terminal observation is unreadable: {0}")]
    Read(#[source] rusqlite::Error),
    #[error("terminal observation is corrupt: {0}")]
    Json(#[source] serde_json::Error),
    #[error("terminal observation would create an unadmitted or resurrected command")]
    InvalidTransition,
    #[error("terminal observation version refused")]
    VersionRefused,
    #[error("terminal observation identity exceeds its bound")]
    IdentityBound,
    #[error("terminal observation differs from its indexed owner or kind")]
    WrongOwnerOrKind,
    #[error("terminal observation identity or phase differs from its event identity")]
    WrongIdentityOrPhase,
}

use crate::SessionStore;
use grapt_store::event::session_terminal::{self, TerminalFact, TerminalState};
use grapt_store::{AggregateId, AppendInput, EventStore};
use grapt_types::{DeterministicAuthorities, EventId, EventVersion, OperationId, SessionId};
use rusqlite::OptionalExtension;

pub fn record(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    fact: &TerminalFact,
) -> Result<(), TerminalError> {
    let previous = latest(store, fact.session(), fact.operation())?;
    match (previous.as_ref(), fact.state()) {
        (None, TerminalState::Starting) => {
            SessionStore::over(store).record(fact.session())?;
        }
        (Some(previous), state)
            if previous.state() == &TerminalState::Starting
                && state != &TerminalState::Starting => {}
        (Some(previous), state) if state != &TerminalState::Starting && previous == fact => {
            return Ok(())
        }
        _ => return Err(TerminalError::InvalidTransition),
    }
    let aggregate = AggregateId::Session(fact.session().clone());
    store.elect_writer(&aggregate)?;
    let writer = store.fencing_token(&aggregate)?;
    let event = identity(
        fact.session(),
        fact.operation(),
        fact.state() == &TerminalState::Starting,
    )?;
    let data = session_terminal::encode(fact);
    let (_, notices) = store.append(
        AppendInput {
            id: &event,
            aggregate,
            writer,
            kind_name: session_terminal::KIND,
            version: EventVersion::new(1).ok_or(TerminalError::VersionRefused)?,
            created_ms: authorities.now().as_millis(),
            data: &data,
        },
        &mut [],
    )?;
    notices.discard();
    Ok(())
}

/// Admission and final observation have distinct stable event identities. Two
/// primary-key reads find either outcome regardless of the Session's lifetime.
/// The event store still owns fencing, commit and exact-retry reconciliation.
fn identity(
    session: &SessionId,
    operation: &OperationId,
    starting: bool,
) -> Result<EventId, TerminalError> {
    if session.as_str().len() > session_terminal::MAX_ID_BYTES
        || operation.as_str().len() > session_terminal::MAX_ID_BYTES
    {
        return Err(TerminalError::IdentityBound);
    }
    let digest = grapt_store::event::canonical_hash_hex(&serde_json::json!({
        "sessionID":session.as_str(), "operationID":operation.as_str(), "starting":starting
    }));
    format!("evt_terminal_{digest}")
        .parse()
        .map_err(TerminalError::from)
}

pub fn latest(
    store: &EventStore,
    session: &SessionId,
    operation: &OperationId,
) -> Result<Option<TerminalFact>, TerminalError> {
    let starting = identity(session, operation, true)?;
    let terminal = identity(session, operation, false)?;
    let row: Option<(String, bool, bool)> = store
        .connection()
        .query_row(
            "SELECT CASE WHEN length(CAST(data AS BLOB)) <= 131072 THEN data END,
                aggregate_family = 'session' AND aggregate_id = ?3
                    AND type = 'session.terminal.observed.1', id = ?1
             FROM event WHERE id IN (?1, ?2) ORDER BY seq DESC LIMIT 1",
            rusqlite::params![starting.as_str(), terminal.as_str(), session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(TerminalError::Read)?;
    row.map(|(data, belongs, starting)| {
        if !belongs {
            return Err(TerminalError::WrongOwnerOrKind);
        }
        let value = serde_json::from_str(&data).map_err(TerminalError::Json)?;
        let fact = session_terminal::decode(&value)?;
        if fact.session() != session
            || fact.operation() != operation
            || (fact.state() == &TerminalState::Starting) != starting
        {
            return Err(TerminalError::WrongIdentityOrPhase);
        }
        Ok(fact)
    })
    .transpose()
}
