//! A person's direct shell commands, recorded on their Session.
//!
//! `session.shell.started` names the command before it runs and
//! `session.shell.ended` its status, exit code and bounded output after, so a
//! command interrupted by a crash still shows that it was launched.
use crate::{CommittedPosition, SessionStore};
use grapt_store::{AggregateId, AppendInput, Appended, EventStore};
use grapt_types::{DeterministicAuthorities, EventId, EventVersion, MessageId, SessionId};
use serde::{Deserialize, Serialize};

const STARTED: &str = "session.shell.started";
const ENDED: &str = "session.shell.ended";
/// The longest command a person may run this way.
pub const MAX_COMMAND_BYTES: usize = 16 * 1024;
/// The most combined output one record keeps.
pub const MAX_OUTPUT_BYTES: usize = 32 * 1024;
/// The most records one read returns: the newest.
pub const MAX_RECORDS: usize = 128;
/// Above the largest valid payload, every byte escaped to two.
const MAX_DATA_BYTES: usize = 2 * (MAX_COMMAND_BYTES + MAX_OUTPUT_BYTES) + 1024;

#[derive(Debug, thiserror::Error)]
pub enum ShellRecordError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Write(#[from] grapt_store::WriteError),
    #[error("{0}")]
    Session(#[from] crate::SessionStoreError),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Identity(#[from] grapt_types::IdError),
    #[error("{0}")]
    Range(#[from] std::num::TryFromIntError),
    #[error("{0}")]
    Visibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("shell command must be nonempty text of at most 16 KiB")]
    Command,
    #[error("shell record {0} is invalid")]
    Invalid(&'static str),
    #[error("shell record event identity repeated")]
    Repeated,
}

/// How a command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellStatus {
    Exited,
    Timeout,
    Killed,
}

/// What a finished command left behind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellResult {
    pub status: ShellStatus,
    /// The process exit code, when it exited.
    pub exit: Option<i64>,
    /// Combined output, at most [`MAX_OUTPUT_BYTES`].
    pub output: String,
    /// Bytes the command produced before any cut.
    pub size: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellEnded {
    pub position: CommittedPosition,
    pub result: ShellResult,
}

/// One command as its Session shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellRecord {
    pub started: CommittedPosition,
    /// The `sh_` identity both events share.
    pub shell: String,
    /// The transcript row identity.
    pub message: MessageId,
    pub command: String,
    /// `None` while running, or when the process that ran it stopped first.
    pub ended: Option<ShellEnded>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Started {
    #[serde(rename = "sessionID")]
    session: String,
    #[serde(rename = "shellID")]
    shell: String,
    #[serde(rename = "messageID")]
    message: String,
    command: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ended {
    #[serde(rename = "sessionID")]
    session: String,
    #[serde(rename = "shellID")]
    shell: String,
    status: ShellStatus,
    exit: Option<i64>,
    output: String,
    size: u64,
    truncated: bool,
}

/// Record that `command` ran as row `message` and how it ended: both events
/// commit together, under a shell identity minted here, which is returned.
pub fn record(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    message: &MessageId,
    command: &str,
    result: &ShellResult,
) -> Result<String, ShellRecordError> {
    if command.trim().is_empty() || command.len() > MAX_COMMAND_BYTES {
        return Err(ShellRecordError::Command);
    }
    if result.output.len() > MAX_OUTPUT_BYTES {
        return Err(ShellRecordError::Invalid("output"));
    }
    let shell = format!("sh_{}", authorities.mint().as_str());
    let started = serde_json::to_value(Started {
        session: session.as_str().into(),
        shell: shell.clone(),
        message: message.as_str().into(),
        command: command.into(),
    })?;
    let ended = serde_json::to_value(Ended {
        session: session.as_str().into(),
        shell: shell.clone(),
        status: result.status,
        exit: result.exit,
        output: result.output.clone(),
        size: result.size,
        truncated: result.truncated,
    })?;
    let aggregate = AggregateId::Session(session.clone());
    let writer = store.fencing_token(&aggregate)?;
    let tx = store.governed_transaction()?;
    SessionStore::new(&tx).record(session)?;
    for (kind, data) in [(STARTED, &started), (ENDED, &ended)] {
        let event: EventId = format!("evt_{}", authorities.mint().as_str()).parse()?;
        let created_ms = authorities.now().as_millis();
        if created_ms < 0 {
            return Err(ShellRecordError::Invalid("time"));
        }
        let appended = EventStore::append_within(
            &tx,
            AppendInput {
                id: &event,
                aggregate: aggregate.clone(),
                writer,
                kind_name: kind,
                version: EventVersion::new(1).ok_or(ShellRecordError::Invalid("version"))?,
                created_ms,
                data,
            },
            &mut [],
        )?;
        if !matches!(appended, Appended::Committed { .. }) {
            return Err(ShellRecordError::Repeated);
        }
    }
    tx.commit()?.discard();
    Ok(shell)
}

/// The Session's visible commands started at or after `from` and before
/// `until`, oldest first: at most [`MAX_RECORDS`], the newest. Each decodes
/// whole; an oversized or malformed row refuses the read.
pub fn records(
    connection: &rusqlite::Connection,
    session: &SessionId,
    from: u64,
    until: Option<u64>,
) -> Result<Vec<ShellRecord>, ShellRecordError> {
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(connection, session)?.sql("seq");
    let mut query = connection.prepare(&format!(
        "SELECT CASE WHEN length(CAST(id AS BLOB)) <= 256 THEN id END, seq, created, type,
             CASE WHEN length(CAST(data AS BLOB)) <= ?2 THEN data END
             FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND type IN ('session.shell.started.1', 'session.shell.ended.1')
             AND seq >= ?3 AND (?4 IS NULL OR seq < ?4) AND {visible}
             ORDER BY seq DESC LIMIT ?5"
    ))?;
    // A bound past every representable sequence is no bound at all.
    let until = until.and_then(|until| i64::try_from(until).ok());
    // Two events a command: the newest records, and any end without its start.
    let mut rows = query.query((
        session.as_str(),
        i64::try_from(MAX_DATA_BYTES)?,
        i64::try_from(from).unwrap_or(i64::MAX),
        until,
        i64::try_from(2 * MAX_RECORDS)?,
    ))?;
    let mut newest = Vec::new();
    while let Some(row) = rows.next()? {
        let id: Option<String> = row.get(0)?;
        let seq: i64 = row.get(1)?;
        let created_ms: i64 = row.get(2)?;
        let kind: String = row.get(3)?;
        let raw: Option<String> = row.get(4)?;
        newest.push((id, seq, created_ms, kind, raw));
    }
    let mut found: Vec<ShellRecord> = Vec::new();
    for (id, seq, created_ms, kind, raw) in newest.into_iter().rev() {
        if created_ms < 0 {
            return Err(ShellRecordError::Invalid("time"));
        }
        let position = CommittedPosition {
            event: id.ok_or(ShellRecordError::Invalid("identity"))?.parse()?,
            seq: u64::try_from(seq)?,
            created_ms,
        };
        let raw = raw.ok_or(ShellRecordError::Invalid("size"))?;
        if kind == "session.shell.started.1" {
            let data: Started = serde_json::from_str(&raw)?;
            if data.session != session.as_str()
                || !data.shell.starts_with("sh_")
                || data.command.len() > MAX_COMMAND_BYTES
            {
                return Err(ShellRecordError::Invalid("start"));
            }
            found.push(ShellRecord {
                started: position,
                shell: data.shell,
                message: data.message.parse()?,
                command: data.command,
                ended: None,
            });
        } else {
            let data: Ended = serde_json::from_str(&raw)?;
            let started = found
                .iter_mut()
                .rev()
                .find(|record| record.shell == data.shell);
            // An end whose start fell before `from` belongs to an earlier read.
            let Some(started) = started else { continue };
            if data.session != session.as_str()
                || data.output.len() > MAX_OUTPUT_BYTES
                || started.ended.is_some()
            {
                return Err(ShellRecordError::Invalid("end"));
            }
            started.ended = Some(ShellEnded {
                position,
                result: ShellResult {
                    status: data.status,
                    exit: data.exit,
                    output: data.output,
                    size: data.size,
                    truncated: data.truncated,
                },
            });
        }
    }
    let excess = found.len().saturating_sub(MAX_RECORDS);
    found.drain(..excess);
    Ok(found)
}

/// The visible command whose start committed at `seq`, with its end.
pub fn record_at(
    connection: &rusqlite::Connection,
    session: &SessionId,
    seq: u64,
) -> Result<Option<ShellRecord>, ShellRecordError> {
    // Both events commit in one transaction, so the end is the next position.
    let until = seq
        .checked_add(2)
        .ok_or(ShellRecordError::Invalid("position"))?;
    Ok(records(connection, session, seq, Some(until))?
        .into_iter()
        .find(|record| record.started.seq == seq))
}

#[cfg(test)]
mod tests;
