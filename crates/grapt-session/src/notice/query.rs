//! Shared notice bounds, append validation, and bounded row reads.
use crate::{CommittedPosition, SessionStore};
use grapt_store::{
    AggregateId, AppendInput, Appended, EventStore, FencedWriter, GovernedTransaction,
};
use grapt_types::{DeterministicAuthorities, EventId, EventVersion, SessionId};
use serde::de::DeserializeOwned;

const KIND: &str = "session.notice.recorded";

/// The most sources one notice names.
pub const MAX_UNAVAILABLE: usize = 64;
/// The most bytes of one source or reason.
pub const MAX_NOTICE_TEXT_BYTES: usize = 256;
/// The most notices a transcript reader is given: the newest ones.
pub const MAX_NOTICES: usize = 128;
/// The most distinct unknown kinds one read reports, and the most bytes of
/// each kind name it keeps.
pub const MAX_SKIPPED_KINDS: usize = 8;
pub const MAX_SKIPPED_KIND_BYTES: usize = 64;
/// The most bytes one notice's stored data may have, at write and at read.
/// Above the worst case: 64 sources of two 256-byte parts, every byte a
/// quote or backslash escaped to two.
pub const MAX_NOTICE_DATA_BYTES: usize = 128 * 1024;

/// `text` cut to at most `bytes` on a character boundary.
pub(super) fn cut_to_bytes(text: &str, bytes: usize) -> String {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

pub(super) fn bounded(text: &str) -> String {
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut end = text.len().min(MAX_NOTICE_TEXT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Append one notice row of any kind inside `tx`: the one bounded write
/// every kind shares.
pub(crate) fn append_in(
    tx: &GovernedTransaction<'_>,
    aggregate: AggregateId,
    writer: FencedWriter,
    authorities: &DeterministicAuthorities<'_>,
    data: &serde_json::Value,
) -> Result<CommittedPosition, String> {
    if data.to_string().len() > MAX_NOTICE_DATA_BYTES {
        return Err("notice data exceeds its byte bound".into());
    }
    let event: EventId = format!("evt_{}", authorities.mint().as_str())
        .parse()
        .map_err(|error: grapt_types::IdError| error.to_string())?;
    let created_ms = authorities.now().as_millis();
    if created_ms < 0 {
        return Err("notice time is negative".into());
    }
    let appended = EventStore::append_within(
        tx,
        AppendInput {
            id: &event,
            aggregate,
            writer,
            kind_name: KIND,
            version: EventVersion::new(1).ok_or("notice version refused")?,
            created_ms,
            data,
        },
        &mut [],
    )
    .map_err(|error| error.to_string())?;
    let Appended::Committed { seq } = appended else {
        return Err("notice event identity repeated".into());
    };
    Ok(CommittedPosition {
        event,
        seq,
        created_ms,
    })
}

pub(super) fn record_data_notice(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    data: &serde_json::Value,
) -> Result<CommittedPosition, String> {
    let aggregate = AggregateId::Session(session.clone());
    let writer = store
        .fencing_token(&aggregate)
        .map_err(|error| error.to_string())?;
    let tx = store
        .governed_transaction()
        .map_err(|error| error.to_string())?;
    SessionStore::new(&tx)
        .record(session)
        .map_err(|error| error.to_string())?;
    let position = append_in(&tx, aggregate, writer, authorities, data)?;
    tx.commit().map_err(|error| error.to_string())?.discard();
    Ok(position)
}

/// Product text as every notice stores it: present, bounded, no controls.
pub(super) fn valid_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_NOTICE_TEXT_BYTES && !text.chars().any(char::is_control)
}

/// The Session's newest notice rows of one `kind`, at most [`MAX_NOTICES`],
/// oldest first, each decoded whole: an oversized or malformed row refuses.
pub(super) fn kind_rows<T: DeserializeOwned>(
    connection: &rusqlite::Connection,
    session: &SessionId,
    kind: &str,
) -> Result<Vec<(CommittedPosition, T)>, String> {
    matching_rows(connection, session, kind, None, MAX_NOTICES)
}

/// As [`kind_rows`], at most `limit` rows, only those naming `key` when it
/// is given.
pub(crate) fn matching_rows<T: DeserializeOwned>(
    connection: &rusqlite::Connection,
    session: &SessionId,
    kind: &str,
    key: Option<&str>,
    limit: usize,
) -> Result<Vec<(CommittedPosition, T)>, String> {
    matching_rows_at(connection, session, kind, key, limit, None)
}

pub(crate) fn kind_rows_at<T: DeserializeOwned>(
    connection: &rusqlite::Connection,
    session: &SessionId,
    kind: &str,
    at: Option<u64>,
) -> Result<Vec<(CommittedPosition, T)>, String> {
    matching_rows_at(
        connection,
        session,
        kind,
        None,
        if at.is_some() { 1 } else { MAX_NOTICES },
        at,
    )
}

pub(super) fn matching_rows_at<T: DeserializeOwned>(
    connection: &rusqlite::Connection,
    session: &SessionId,
    kind: &str,
    key: Option<&str>,
    limit: usize,
    at: Option<u64>,
) -> Result<Vec<(CommittedPosition, T)>, String> {
    let at = at
        .map(i64::try_from)
        .transpose()
        .map_err(|error| error.to_string())?;
    let visible = conversation_rows(connection, session)?;
    let mut query = connection
        .prepare(&format!(
            "SELECT CASE WHEN length(CAST(id AS BLOB)) <= 256 THEN id END, seq, created,
             CASE WHEN length(CAST(data AS BLOB)) <= ?3 THEN data END
             FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND type = 'session.notice.recorded.1' AND json_extract(data, '$.kind') = ?4
             AND (?5 IS NULL OR json_extract(data, '$.key') = ?5) AND (?6 IS NULL OR seq = ?6)
             AND {visible} ORDER BY seq DESC LIMIT ?2"
        ))
        .map_err(|error| error.to_string())?;
    let limit = i64::try_from(limit).map_err(|error| error.to_string())?;
    let mut rows = query
        .query((
            session.as_str(),
            limit,
            MAX_NOTICE_DATA_BYTES as i64,
            kind,
            key,
            at,
        ))
        .map_err(|error| error.to_string())?;
    let mut found = Vec::new();
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        let id: String = row.get(0).map_err(|error| error.to_string())?;
        let seq: i64 = row.get(1).map_err(|error| error.to_string())?;
        let created_ms: i64 = row.get(2).map_err(|error| error.to_string())?;
        let raw: String = row.get(3).map_err(|error| error.to_string())?;
        if created_ms < 0 {
            return Err(format!("{kind} notice time is negative"));
        }
        let data: T = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        found.push((
            CommittedPosition {
                event: id
                    .parse()
                    .map_err(|error: grapt_types::IdError| error.to_string())?,
                seq: u64::try_from(seq).map_err(|error| error.to_string())?,
                created_ms,
            },
            data,
        ));
    }
    found.reverse();
    Ok(found)
}

pub(super) fn conversation_rows(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<String, String> {
    grapt_store::history_visibility::HistoryVisibility::read(connection, session)
        .map(|visible| visible.sql("seq"))
        .map_err(|error| error.to_string())
}
