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
/// The longest explanation a command keeps, measured JSON-encoded: escaped
/// control bytes count six each, so the detail always fits the public
/// row's metadata object.
pub const MAX_DETAIL_BYTES: usize = 4 * 1024;
/// The most commands one read returns: the oldest in its range.
pub const MAX_RECORDS: usize = 128;
/// The largest stored payload. JSON escapes a control byte to six bytes
/// (`\u0001`), so kept output can grow sixfold; the writer refuses or trims
/// anything larger and every reader admits exactly this much.
pub const MAX_DATA_BYTES: usize = 6 * MAX_OUTPUT_BYTES + MAX_DETAIL_BYTES + 1024;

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
    #[error("shell record event identity is already used")]
    Repeated,
    #[error("shell command has no recorded start, or already ended")]
    NotRunning,
}

/// How a command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellStatus {
    Exited,
    Timeout,
    /// Stopped before it finished.
    Killed,
    /// Permission, plan mode or the sandbox refused it: it never ran.
    Refused,
    /// It may have run, but its result could not be read.
    Lost,
}

/// The output a command left, as kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellOutput {
    /// The tail of the combined output, at most [`MAX_OUTPUT_BYTES`].
    pub text: String,
    /// Bytes the command produced before any cut.
    pub size: u64,
    pub truncated: bool,
}

/// What a finished command left behind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellResult {
    pub status: ShellStatus,
    /// The process exit code, when it exited.
    pub exit: Option<i64>,
    /// `None` when no output was collected, which is not the same as empty.
    pub output: Option<ShellOutput>,
    /// Why it was refused or lost, at most [`MAX_DETAIL_BYTES`] encoded.
    pub detail: Option<String>,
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

/// The commands of one range, and where any beyond the read bound begin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellRange {
    pub records: Vec<ShellRecord>,
    /// The start position of the first command left out, if any were.
    pub omitted_at: Option<u64>,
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
    output: Option<String>,
    size: Option<u64>,
    truncated: Option<bool>,
    detail: Option<String>,
}

/// Record that `command` is about to run as row `message`, under a shell
/// identity minted here, which is returned. `event`, when given, is the
/// caller's identity for the start.
pub fn start(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    message: &MessageId,
    command: &str,
    event: Option<&EventId>,
) -> Result<String, ShellRecordError> {
    if command.trim().is_empty() || command.len() > MAX_COMMAND_BYTES {
        return Err(ShellRecordError::Command);
    }
    let shell = format!("sh_{}", authorities.mint().as_str());
    let data = serde_json::to_value(Started {
        session: session.as_str().into(),
        shell: shell.clone(),
        message: message.as_str().into(),
        command: command.into(),
    })?;
    if data.to_string().len() > MAX_DATA_BYTES {
        return Err(ShellRecordError::Command);
    }
    append(store, authorities, session, (STARTED, &data), event)?;
    Ok(shell)
}

/// Record how the started command `shell` ended. Output is trimmed from its
/// front until the stored payload fits [`MAX_DATA_BYTES`], so no valid result
/// can store a row its readers refuse.
pub fn end(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    shell: &str,
    result: &ShellResult,
) -> Result<(), ShellRecordError> {
    if !running(store.connection(), session, shell)? {
        return Err(ShellRecordError::NotRunning);
    }
    let detail = result
        .detail
        .as_deref()
        .map(|detail| encoded_tail(detail, MAX_DETAIL_BYTES));
    let mut output = result.output.clone();
    if let Some(kept) = &mut output {
        let (text, cut) = tail(&kept.text, MAX_OUTPUT_BYTES);
        kept.truncated |= cut;
        kept.text = text.to_owned();
    }
    loop {
        let data = serde_json::to_value(Ended {
            session: session.as_str().into(),
            shell: shell.into(),
            status: result.status,
            exit: result.exit,
            output: output.as_ref().map(|kept| kept.text.clone()),
            size: output.as_ref().map(|kept| kept.size),
            truncated: output.as_ref().map(|kept| kept.truncated),
            detail: detail.map(str::to_owned),
        })?;
        if data.to_string().len() <= MAX_DATA_BYTES {
            return append(store, authorities, session, (ENDED, &data), None);
        }
        // Halve the kept tail; escaped text shrinks with it, so this ends.
        let Some(kept) = &mut output else {
            return Err(ShellRecordError::Invalid("size"));
        };
        let (text, _) = tail(&kept.text, kept.text.len() / 2);
        kept.text = text.to_owned();
        kept.truncated = true;
    }
}

/// The last `limit` bytes of `text` on a character boundary, and whether any
/// were cut.
fn tail(text: &str, limit: usize) -> (&str, bool) {
    let mut start = text.len().saturating_sub(limit);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    (&text[start..], start > 0)
}

/// The longest tail of `text` whose JSON string encoding, quotes excluded,
/// is at most `limit` bytes.
fn encoded_tail(text: &str, limit: usize) -> &str {
    let mut total = 0usize;
    let mut start = text.len();
    for (at, character) in text.char_indices().rev() {
        total = total.saturating_add(encoded_width(character));
        if total > limit {
            break;
        }
        start = at;
    }
    &text[start..]
}

/// The JSON-encoded bytes of `text`, quotes excluded.
fn encoded_len(text: &str) -> usize {
    text.chars().fold(0usize, |total, character| {
        total.saturating_add(encoded_width(character))
    })
}

fn encoded_width(character: char) -> usize {
    match character {
        '"' | '\\' | '\u{0008}' | '\u{0009}' | '\u{000A}' | '\u{000C}' | '\u{000D}' => 2,
        '\u{0000}'..='\u{001F}' => 6,
        other => other.len_utf8(),
    }
}

fn append(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    (kind, data): (&'static str, &serde_json::Value),
    event: Option<&EventId>,
) -> Result<(), ShellRecordError> {
    let event = match event {
        Some(event) => event.clone(),
        None => format!("evt_{}", authorities.mint().as_str()).parse()?,
    };
    let created_ms = authorities.now().as_millis();
    if created_ms < 0 {
        return Err(ShellRecordError::Invalid("time"));
    }
    let aggregate = AggregateId::Session(session.clone());
    let writer = store.fencing_token(&aggregate)?;
    let tx = store.governed_transaction()?;
    SessionStore::new(&tx).record(session)?;
    let appended = EventStore::append_within(
        &tx,
        AppendInput {
            id: &event,
            aggregate,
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
    tx.commit()?.discard();
    Ok(())
}

/// Whether `shell` has a start and no end yet.
fn running(
    connection: &rusqlite::Connection,
    session: &SessionId,
    shell: &str,
) -> Result<bool, ShellRecordError> {
    let (started, ended): (i64, i64) = connection.query_row(
        "SELECT COALESCE(SUM(type = 'session.shell.started.1'), 0),
                COALESCE(SUM(type = 'session.shell.ended.1'), 0)
         FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
         AND type IN ('session.shell.started.1', 'session.shell.ended.1')
         AND length(CAST(data AS BLOB)) <= ?3
         AND json_extract(data, '$.shellID') = ?2",
        (session.as_str(), shell, i64::try_from(MAX_DATA_BYTES)?),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(started == 1 && ended == 0)
}

/// The Session's visible commands started at or after `from` and before
/// `until`, oldest first, each with the end it recorded before `until`. At
/// most [`MAX_RECORDS`] are returned: the OLDEST, so a growing range never
/// shifts what an earlier read returned. Each decodes whole; an oversized or
/// malformed row refuses the read.
pub fn records(
    connection: &rusqlite::Connection,
    session: &SessionId,
    from: u64,
    until: Option<u64>,
) -> Result<ShellRange, ShellRecordError> {
    let until = until.and_then(|until| i64::try_from(until).ok());
    let from = i64::try_from(from).unwrap_or(i64::MAX);
    let mut starts = starts(
        connection,
        session,
        "seq >= ?2 AND (?3 IS NULL OR seq < ?3)",
        (from, until),
    )?;
    let omitted_at = starts.get(MAX_RECORDS).map(|record| record.started.seq);
    starts.truncate(MAX_RECORDS);
    attach_ends(connection, session, &mut starts, until)?;
    Ok(ShellRange {
        records: starts,
        omitted_at,
    })
}

/// The visible command whose start committed at `seq`, with its end.
pub fn record_at(
    connection: &rusqlite::Connection,
    session: &SessionId,
    seq: u64,
) -> Result<Option<ShellRecord>, ShellRecordError> {
    let seq = i64::try_from(seq)?;
    let mut found = starts(connection, session, "seq = ?2 AND ?3 IS NULL", (seq, None))?;
    attach_ends(connection, session, &mut found, None)?;
    Ok(found.pop())
}

/// Visible starts matching `window` over `?2`/`?3`, oldest first, at most
/// one past [`MAX_RECORDS`].
fn starts(
    connection: &rusqlite::Connection,
    session: &SessionId,
    window: &str,
    (low, high): (i64, Option<i64>),
) -> Result<Vec<ShellRecord>, ShellRecordError> {
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(connection, session)?.sql("seq");
    let mut query = connection.prepare(&format!(
        "SELECT CASE WHEN length(CAST(id AS BLOB)) <= 256 THEN id END, seq, created,
             CASE WHEN length(CAST(data AS BLOB)) <= ?4 THEN data END
             FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND type = 'session.shell.started.1' AND {window} AND {visible}
             ORDER BY seq ASC LIMIT ?5"
    ))?;
    let mut rows = query.query((
        session.as_str(),
        low,
        high,
        i64::try_from(MAX_DATA_BYTES)?,
        i64::try_from(MAX_RECORDS + 1)?,
    ))?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let started = position(row.get(0)?, row.get(1)?, row.get(2)?)?;
        let raw: Option<String> = row.get(3)?;
        let data: Started = serde_json::from_str(&raw.ok_or(ShellRecordError::Invalid("size"))?)?;
        if data.session != session.as_str()
            || !data.shell.starts_with("sh_")
            || data.command.len() > MAX_COMMAND_BYTES
        {
            return Err(ShellRecordError::Invalid("start"));
        }
        found.push(ShellRecord {
            started,
            shell: data.shell,
            message: data.message.parse()?,
            command: data.command,
            ended: None,
        });
    }
    Ok(found)
}

/// Join each start to its end, committed before `until` when given.
fn attach_ends(
    connection: &rusqlite::Connection,
    session: &SessionId,
    records: &mut [ShellRecord],
    until: Option<i64>,
) -> Result<(), ShellRecordError> {
    let Some(first) = records.first() else {
        return Ok(());
    };
    let shells = serde_json::to_string(
        &records
            .iter()
            .map(|record| record.shell.as_str())
            .collect::<Vec<_>>(),
    )?;
    let mut query = connection.prepare(
        "SELECT CASE WHEN length(CAST(id AS BLOB)) <= 256 THEN id END, seq, created,
             CASE WHEN length(CAST(data AS BLOB)) <= ?4 THEN data END
             FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND type = 'session.shell.ended.1' AND seq > ?2 AND (?3 IS NULL OR seq < ?3)
             AND length(CAST(data AS BLOB)) <= ?4
             AND json_extract(data, '$.shellID') IN (SELECT value FROM json_each(?5))
             ORDER BY seq ASC LIMIT ?6",
    )?;
    let mut rows = query.query((
        session.as_str(),
        i64::try_from(first.started.seq)?,
        until,
        i64::try_from(MAX_DATA_BYTES)?,
        shells,
        i64::try_from(MAX_RECORDS + 1)?,
    ))?;
    while let Some(row) = rows.next()? {
        let ended = position(row.get(0)?, row.get(1)?, row.get(2)?)?;
        let raw: Option<String> = row.get(3)?;
        let data: Ended = serde_json::from_str(&raw.ok_or(ShellRecordError::Invalid("size"))?)?;
        let record = records
            .iter_mut()
            .find(|record| record.shell == data.shell)
            .ok_or(ShellRecordError::Invalid("end"))?;
        let output = match (data.output, data.size, data.truncated) {
            (Some(text), Some(size), Some(truncated)) if text.len() <= MAX_OUTPUT_BYTES => {
                Some(ShellOutput {
                    text,
                    size,
                    truncated,
                })
            }
            (None, None, None) => None,
            _ => return Err(ShellRecordError::Invalid("output")),
        };
        if data.session != session.as_str()
            || record.ended.is_some()
            || ended.seq <= record.started.seq
            || data
                .detail
                .as_ref()
                .is_some_and(|detail| encoded_len(detail) > MAX_DETAIL_BYTES)
        {
            return Err(ShellRecordError::Invalid("end"));
        }
        record.ended = Some(ShellEnded {
            position: ended,
            result: ShellResult {
                status: data.status,
                exit: data.exit,
                output,
                detail: data.detail,
            },
        });
    }
    Ok(())
}

fn position(
    id: Option<String>,
    seq: i64,
    created_ms: i64,
) -> Result<CommittedPosition, ShellRecordError> {
    if created_ms < 0 {
        return Err(ShellRecordError::Invalid("time"));
    }
    Ok(CommittedPosition {
        event: id.ok_or(ShellRecordError::Invalid("identity"))?.parse()?,
        seq: u64::try_from(seq)?,
        created_ms,
    })
}

#[cfg(test)]
mod tests;
