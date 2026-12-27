// Copyright 2025 OpenAI
// SPDX-License-Identifier: Apache-2.0
// Keyset direction and SQL limit.
// Modified by Grapt: durable sequence, visible public sources, existing decoders.
//! Select public identities before reading payloads or rendering a history page.
use super::{
    failure_message, shell_message, unreadable_message_row, History, IndexedRow, MessagePage,
    PageRefusal, PromotedRowError, RowSource, ShellRowError, SystemRowError,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum HistoryIndexError {
    #[error("{0}")]
    Query(#[from] rusqlite::Error),
    #[error("public message sequence exceeds SQLite range")]
    SequenceOverflow(#[from] std::num::TryFromIntError),
    #[error("two public messages claim the same identity")]
    DuplicateIdentity,
    #[error("{0}")]
    Coordinate(#[from] RecoveryPointError),
    #[error("{0}")]
    MessageId(#[from] grapt_types::IdError),
    #[error("{0}")]
    Inbox(#[from] grapt_session::inbox::InboxError),
    #[error("history message lacks opening coordinates")]
    MissingOpening,
    #[error("selected input has no admission coordinates")]
    MissingInputCoordinates,
    #[error("{0}")]
    UserRow(#[from] PromotedRowError),
    #[error("history row {id}: {source}")]
    AssistantRow {
        id: String,
        #[source]
        source: grapt_session::HistoryReadError,
    },
    #[error("{0}")]
    UnreadableGapRow(#[source] SystemRowError),
    #[error("{0}")]
    Compaction(#[from] crate::history_compaction::CompactionHistoryError),
    #[error("selected compaction is absent")]
    MissingCompaction,
    #[error("{0}")]
    ExecutionFailureRead(#[from] grapt_session::execution::ExecutionError),
    #[error("selected failure is absent")]
    MissingFailure,
    #[error("execution failure has no public class")]
    MissingFailureClass,
    #[error("{0}")]
    FailureRender(#[source] SystemRowError),
    #[error("history row {id}: {source}")]
    NoticeRead {
        id: String,
        #[source]
        source: grapt_session::notice::NoticeError,
    },
    #[error("history row {id}: {source}")]
    NoticeAppend {
        id: String,
        #[source]
        source: crate::history_notices::HistoryNoticeError,
    },
    #[error("history row {id}: selected notice did not produce exactly one public row")]
    NoticeRowCount { id: String },
    #[error("selected notice is absent")]
    MissingNotice,
    #[error("history row {id}: {source}")]
    ShellRead {
        id: String,
        #[source]
        source: grapt_session::shell::ShellRecordError,
    },
    #[error("selected shell command is absent")]
    MissingShell,
    #[error("{0}")]
    ShellRender(#[from] ShellRowError),
    #[error("public history identity changed during its read")]
    IdentityChanged,
}

impl From<HistoryIndexError> for PageRefusal {
    fn from(error: HistoryIndexError) -> Self {
        Self::Failed(error.to_string())
    }
}
use crate::history_compaction::compaction_at;
use grapt_engine::continuation::history_coordinates::{
    selected, sources, unique_sequence, IndexSource, PublicRow, RecoveryPointError,
};
use grapt_store::commit_projection::ProjectionConnection as Connection;
use grapt_types::{MessageId, SessionId};
use std::collections::BTreeMap;

/// Rows beyond the requested page one read may skip while refilling it.
///
/// An unreadable opening has no identity to return, so the page keeps selecting
/// until it has a full page or runs out of history. Without a bound, a Session
/// whose openings are all unreadable would walk its whole history on one poll.
/// Past this many skipped rows the read refuses and names the bound, because an
/// empty page with no cursor would read as "no further history".
const MAX_PAGE_REFILL_ROWS: usize = 512;

fn lookup(
    connection: &Connection,
    sql: &str,
    session: &SessionId,
    id: &str,
) -> Result<Option<PublicRow>, HistoryIndexError> {
    let mut query = connection.prepare(&format!(
        "{sql} SELECT seq,id,source FROM public WHERE id=?2 LIMIT 2"
    ))?;
    let mut rows = query
        .query_map((session.as_str(), id), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.len() > 1 {
        return Err(HistoryIndexError::DuplicateIdentity);
    }
    let row = rows.pop().map(selected).transpose()?;
    if let Some(row) = &row {
        unique_sequence(connection, sql, session, row.seq)?;
    }
    Ok(row)
}

/// Select one page's public rows, skipping openings that cannot name
/// themselves.
///
/// Returns whether the walk is ascending, the rows the page will return (at
/// most `limit`), and EVERY sequence the walk visited, which is what bounds the
/// gap span afterwards.
///
/// An opening whose own payload did not decode cannot name itself, so it has no
/// public identity and cannot be a row; it is skipped and the read moves on.
/// Truncating to `limit` before that skip lets one unreadable opening consume
/// the whole page and return `data: []` with no cursor, which reads as "no
/// further history" — the exact lie this page must not tell.
///
/// The refill is bounded: past [`MAX_PAGE_REFILL_ROWS`] skipped rows in one
/// direction nothing displayable remains to carry a cursor, so the read refuses
/// and names the bound rather than serving an empty page.
fn select_page_rows(
    connection: &Connection,
    sql: &str,
    session: &SessionId,
    page: &MessagePage,
    anchor: Option<i64>,
) -> Result<(bool, Vec<PublicRow>, Vec<i64>), PageRefusal> {
    let ascending = page.ascending();
    let operator = if ascending { ">" } else { "<" };
    let order = if ascending { "ASC" } else { "DESC" };
    let mut query = connection
        .prepare(&format!(
            "{sql} SELECT seq,id,source FROM public WHERE (?2 IS NULL OR seq {operator} ?2)
             ORDER BY seq {order} LIMIT ?3"
        ))
        .map_err(|error| error.to_string())?;
    let probe = i64::try_from(page.limit + 1).map_err(|error| error.to_string())?;
    let refill = page.limit.saturating_add(MAX_PAGE_REFILL_ROWS);
    let mut cursor = anchor;
    let mut visited: Vec<i64> = Vec::new();
    let mut rows: Vec<PublicRow> = Vec::new();
    while rows.len() <= page.limit {
        if visited.len() > refill {
            return Err(format!(
                "more than {refill} public history rows in this direction are unreadable; \
                 the page cannot name a cursor past them"
            )
            .into());
        }
        let batch = query
            .query_map((session.as_str(), cursor, probe), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        let Some(last) = batch.last().map(|row| row.0) else {
            break;
        };
        if batch.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err("two public messages claim the same durable sequence"
                .to_owned()
                .into());
        }
        for raw in batch {
            visited.push(raw.0);
            match selected(raw) {
                Ok(row) => rows.push(row),
                Err(RecoveryPointError::UnreadableAssistantOpening) => {}
                Err(error) => return Err(error.to_string().into()),
            }
        }
        cursor = Some(last);
    }
    rows.truncate(page.limit);
    Ok((ascending, rows, visited))
}

struct Selection {
    anchor: Option<i64>,
    ascending: bool,
    rows: Vec<PublicRow>,
    visited: Vec<i64>,
}

fn select_public(
    connection: &Connection,
    session: &SessionId,
    page: &MessagePage,
) -> Result<Selection, PageRefusal> {
    let sql = sources(connection, session).map_err(|error| error.to_string())?;
    let anchor = page
        .cursor
        .as_ref()
        .map(|cursor| {
            lookup(connection, &sql, session, cursor.id.as_inner().as_str())?
                .ok_or(PageRefusal::StaleCursor)
        })
        .transpose()?;
    let anchor = anchor
        .map(|row| i64::try_from(row.seq))
        .transpose()
        .map_err(|error| error.to_string())?;
    let (ascending, selected_rows, visited) =
        select_page_rows(connection, &sql, session, page, anchor)?;
    Ok(Selection {
        anchor,
        ascending,
        rows: selected_rows,
        visited,
    })
}

impl History<'_, '_> {
    /// Select the same visible identities and cursor positions as the public
    /// routes. Avoid fetching input text and never project tool artifacts.
    pub(super) fn listing(
        &self,
        session: &SessionId,
        page: &MessagePage,
    ) -> Result<Vec<serde_json::Value>, PageRefusal> {
        use serde_json::json;
        let mut rows =
            select_public(self.application.inbox().store().connection(), session, page)?.rows;
        if page.previous() {
            rows.reverse();
        }
        let coordinates = self.input_coordinates(session, &rows)?;
        let mut messages = Vec::with_capacity(rows.len());
        for row in rows {
            if matches!(row.source, IndexSource::Input) {
                let id = row
                    .id
                    .parse::<MessageId>()
                    .map_err(HistoryIndexError::from)?;
                let created = coordinates
                    .get(&id)
                    .ok_or(HistoryIndexError::MissingInputCoordinates)?
                    .created_ms;
                messages.push(match self.input_kind(session, &row)? {
                    Some(kind) => {
                        json!({"id":row.id,"type":kind,"time":{"created":created as f64}})
                    }
                    None => unreadable_summary(&row.id, row.seq)?,
                });
            } else if matches!(row.source, IndexSource::Shell) {
                let record = self.shell_record(session, &row)?;
                let mut time = json!({"created":record.started.created_ms as f64});
                if let Some(end) = record.ended {
                    time["completed"] = json!(end.position.created_ms as f64);
                }
                messages.push(json!({"id":row.id,"type":"shell","time":time}));
            } else {
                // Fold at most one message at a time for its typed timestamps.
                messages.push(summary(&self.public_row(session, row, &coordinates)?)?);
            }
        }
        Ok(messages)
    }

    /// The rows one page carries, and the unreadable owned rows inside the
    /// same span. The span is the page's own cursor range, not the returned
    /// rows': an unreadable row usually has no rendered peer, so a span taken
    /// from the rows would miss exactly the case this reports.
    pub(crate) fn public_page(
        &self,
        session: &SessionId,
        page: &MessagePage,
    ) -> Result<(Vec<IndexedRow>, Vec<grapt_session::HistoryOmission>), PageRefusal> {
        let selected = {
            let held = self.application.inbox();
            let connection = held.store().connection();
            let Selection {
                anchor,
                ascending,
                rows: selected_rows,
                visited,
            } = select_public(connection, session, page)?;
            // A page's span is the durable range its own rows cover, extended
            // to the next public row this page did not return. Content rows
            // FOLLOW their message's opening row, so a span taken from the
            // rendered rows alone would stop short of exactly the rows that can
            // fail to decode. The bounds therefore come from the EFFECTIVE SQL
            // direction, not from `previous()`: an ascending walk covers
            // `(anchor, boundary)` and a descending walk covers
            // `(boundary, anchor)`. Using the cursor direction instead scans the
            // wrong range — an initial descending page would scan from the
            // beginning of history, and a descending next page would produce an
            // empty span because its anchor sits above its probe.
            let last_returned = selected_rows
                .last()
                .map(|row| i64::try_from(row.seq))
                .transpose()
                .map_err(|error| error.to_string())?;
            // The boundary is the NEAREST visited row beyond the last returned
            // one. An unreadable opening skipped inside the page is therefore
            // scanned here (its content falls between two returned rows), and
            // one skipped past the page's end is left to the next page.
            let boundary = if ascending {
                visited
                    .iter()
                    .copied()
                    .filter(|seq| last_returned.is_none_or(|last| *seq > last))
                    .min()
            } else {
                visited
                    .iter()
                    .copied()
                    .filter(|seq| last_returned.is_none_or(|last| *seq < last))
                    .max()
            };
            let (after, through) = if ascending {
                // A page that ran out of history has no next row, so its span
                // reaches the end: the older tail it returned is exactly what
                // must be checked for gaps.
                (
                    anchor,
                    boundary
                        .map(|seq| seq.saturating_sub(1))
                        .unwrap_or(i64::MAX),
                )
            } else {
                (
                    boundary,
                    anchor.map(|seq| seq.saturating_sub(1)).unwrap_or(i64::MAX),
                )
            };
            // An empty or unrepresentable span reports no gaps, never a
            // made-up one: a negative coordinate cannot bound a real range.
            // `None` for `after` is the honest lower bound of the Session's
            // history, which is what an initial ascending page starts from.
            let after = after.and_then(|after| u64::try_from(after).ok());
            let through = u64::try_from(through).ok();
            let mut rows = selected_rows;
            if page.previous() {
                rows.reverse();
            }
            // A failed scan is not "no gap": it would present a page as
            // complete without having checked. The page's own rows still
            // refuse the read through the same error, as the skip-notice scan
            // above does.
            let omissions = match through {
                Some(through) if after.is_none_or(|after| after < through) => {
                    grapt_session::SessionHistoryStore::over(held.store())
                        .omissions_between(session, after, through)
                        .map_err(|error| error.to_string())?
                }
                _ => Vec::new(),
            };
            (rows, omissions)
        };
        let (rows, omissions) = selected;
        let coordinates = self.input_coordinates(session, &rows)?;
        let rows = rows
            .into_iter()
            .map(|row| {
                self.public_row(session, row, &coordinates)
                    .map_err(PageRefusal::from)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((rows, omissions))
    }

    pub(super) fn public_message(
        &self,
        session: &SessionId,
        id: &MessageId,
    ) -> Result<Option<IndexedRow>, HistoryIndexError> {
        let row = {
            let held = self.application.inbox();
            let connection = held.store().connection();
            lookup(
                connection,
                &sources(connection, session)?,
                session,
                id.as_str(),
            )?
        };
        row.map(|row| {
            let coordinates = self.input_coordinates(session, std::slice::from_ref(&row))?;
            self.public_row(session, row, &coordinates)
        })
        .transpose()
    }

    fn input_coordinates(
        &self,
        session: &SessionId,
        rows: &[PublicRow],
    ) -> Result<BTreeMap<MessageId, grapt_session::inbox::AdmissionCoordinates>, HistoryIndexError>
    {
        let inputs = rows
            .iter()
            .filter(|row| matches!(row.source, IndexSource::Input))
            .map(|row| row.id.parse::<MessageId>().map_err(HistoryIndexError::from))
            .collect::<Result<Vec<_>, _>>()?;
        let coordinates = self
            .application
            .inbox()
            .admission_coordinate_page(session, &inputs)?;
        Ok(inputs.into_iter().zip(coordinates).collect())
    }

    // Use the same classification for a header and a full fetch. Only
    // synthetic inputs expose stored metadata, and only an object can be
    // projected (including the public over-budget metadata fallback).
    fn input_kind(
        &self,
        session: &SessionId,
        row: &PublicRow,
    ) -> Result<Option<String>, HistoryIndexError> {
        let seq = i64::try_from(row.seq)?;
        let kind = self.application.inbox().store().connection().query_row(
            "SELECT CASE
               WHEN length(CAST(text AS BLOB)) > ?4 THEN NULL
               WHEN type = 'user' THEN type
               WHEN length(CAST(description AS BLOB)) > ?4 THEN NULL
               WHEN metadata_json IS NULL THEN type
               WHEN NOT json_valid(metadata_json) THEN NULL
               WHEN json_type(metadata_json) = 'object' THEN type
             END
             FROM session_message WHERE session_id=?1 AND id=?2
             AND seq=?3 AND type IN ('user','synthetic')",
            (
                session.as_str(),
                &row.id,
                seq,
                grapt_types::protocol::MAX_DTO_STRING_BYTES as i64,
            ),
            |row| row.get(0),
        )?;
        Ok(kind)
    }

    fn public_row(
        &self,
        session: &SessionId,
        row: PublicRow,
        coordinates: &BTreeMap<MessageId, grapt_session::inbox::AdmissionCoordinates>,
    ) -> Result<IndexedRow, HistoryIndexError> {
        let unreadable = || {
            let raw = unreadable_message_row(&row.id, row.seq)
                .map_err(HistoryIndexError::UnreadableGapRow)?;
            Ok::<_, HistoryIndexError>(IndexedRow::rendered(row.seq, row.id.clone(), raw))
        };
        let loaded = match row.source {
            IndexSource::Input if self.input_kind(session, &row)?.is_none() => unreadable()?,
            IndexSource::Input => self
                .promoted_user_row_at(
                    session,
                    row.seq,
                    *coordinates
                        .get(&row.id.parse::<MessageId>()?)
                        .ok_or(HistoryIndexError::MissingInputCoordinates)?,
                )
                .map_err(HistoryIndexError::UserRow)?,
            IndexSource::Assistant => {
                let held = self.application.inbox();
                let selected = grapt_session::SessionHistoryStore::over(held.store())
                    .message_at(session, grapt_types::EventSeq::new(row.seq));
                match selected {
                    // The opening's own payload did not decode. Its identity
                    // came from the index, so the row is still real and the page
                    // still has something to show: a gap row keeps the position
                    // and says the message could not be read, instead of
                    // refusing every other message on the page.
                    Ok(None) => unreadable()?,
                    Ok(Some(message)) => IndexedRow {
                        seq: row.seq,
                        id: message.message.as_str().into(),
                        source: RowSource::Assistant(Box::new(message)),
                    },
                    // Any other refusal is a real read failure (a capacity
                    // bound included): naming it unreadable would hide a limit
                    // behind a data claim, so it still refuses.
                    Err(source) => {
                        return Err(HistoryIndexError::AssistantRow { id: row.id, source })
                    }
                }
            }
            IndexSource::Compaction => {
                let committed = compaction_at(&self.application, session, row.seq)?
                    .ok_or(HistoryIndexError::MissingCompaction)?;
                if committed.summary_exceeds_wire_limit(session) {
                    if committed.seq != row.seq || committed.id != row.id {
                        return Err(HistoryIndexError::IdentityChanged);
                    }
                    unreadable()?
                } else {
                    IndexedRow {
                        seq: committed.seq,
                        id: committed.id.clone(),
                        source: RowSource::Compaction(committed),
                    }
                }
            }
            IndexSource::Failure => {
                let held = self.application.inbox();
                let failure = grapt_session::execution::failure_at(
                    held.store().connection(),
                    session,
                    grapt_types::EventSeq::new(row.seq),
                )?
                .ok_or(HistoryIndexError::MissingFailure)?;
                let raw = failure_message(
                    &row.id,
                    failure.position.created_ms,
                    failure
                        .failure
                        .as_ref()
                        .ok_or(HistoryIndexError::MissingFailureClass)?,
                )
                .map_err(HistoryIndexError::FailureRender)?;
                IndexedRow::rendered(failure.position.seq, row.id.clone(), raw)
            }
            IndexSource::Notice => self.notice_row(session, &row)?,
            IndexSource::Shell => {
                let record = self.shell_record(session, &row)?;
                let raw = shell_message(&record)?;
                IndexedRow::rendered(record.started.seq, record.message.as_str().into(), raw)
            }
        };
        if loaded.seq != row.seq || loaded.id != row.id {
            return Err(HistoryIndexError::IdentityChanged);
        }
        Ok(loaded)
    }

    fn shell_record(
        &self,
        session: &SessionId,
        row: &PublicRow,
    ) -> Result<grapt_session::shell::ShellRecord, HistoryIndexError> {
        let held = self.application.inbox();
        let record = grapt_session::shell::record_at(held.store().connection(), session, row.seq)
            .map_err(|source| HistoryIndexError::ShellRead {
                id: row.id.clone(),
                source,
            })?
            .ok_or(HistoryIndexError::MissingShell)?;
        if record.started.seq != row.seq || record.message.as_str() != row.id {
            return Err(HistoryIndexError::IdentityChanged);
        }
        Ok(record)
    }

    fn notice_row(
        &self,
        session: &SessionId,
        row: &PublicRow,
    ) -> Result<IndexedRow, HistoryIndexError> {
        let held = self.application.inbox();
        let notices = grapt_session::notice::read_notice_at(
            held.store().connection(),
            session,
            grapt_types::EventSeq::new(row.seq),
        )
        .map_err(|source| HistoryIndexError::NoticeRead {
            id: row.id.clone(),
            source,
        })?;
        let mut rows = Vec::new();
        crate::history_notices::append(session, notices, &mut rows).map_err(|source| {
            HistoryIndexError::NoticeAppend {
                id: row.id.clone(),
                source,
            }
        })?;
        if rows.len() != 1 {
            return Err(HistoryIndexError::NoticeRowCount { id: row.id.clone() });
        }
        rows.pop().ok_or(HistoryIndexError::MissingNotice)
    }
}

fn unreadable_summary(id: &str, seq: u64) -> Result<serde_json::Value, PageRefusal> {
    let (_, raw) = super::page_bytes::unreadable_item::<std::convert::Infallible>(id, seq)?;
    rendered_summary(&raw)
}

fn rendered_summary(raw: &str) -> Result<serde_json::Value, PageRefusal> {
    #[derive(serde::Deserialize, serde::Serialize)]
    struct Header {
        id: String,
        #[serde(rename = "type")]
        kind: String,
        time: serde_json::Value,
    }
    let header = serde_json::from_str::<Header>(raw).map_err(|error| error.to_string())?;
    serde_json::to_value(header).map_err(|error| error.to_string().into())
}

/// No screenshot, tool result or compaction summary is loaded to render a listing.
fn summary(row: &IndexedRow) -> Result<serde_json::Value, PageRefusal> {
    use serde_json::json;
    match &row.source {
        RowSource::Rendered(raw) => {
            let (_, checked) = super::page_bytes::readable_row(
                row,
                Ok::<_, std::convert::Infallible>(vec![raw.clone()]),
            )?;
            rendered_summary(&checked)
        }
        RowSource::Compaction(commit) => {
            Ok(json!({"id":row.id,"type":"compaction","time":{"created":commit.created as f64}}))
        }
        RowSource::Assistant(message) => {
            if let Some(content) = &message.content {
                let visible = content
                    .items()
                    .iter()
                    .filter(|held| !matches!(held.item.kind(), grapt_types::ContentKind::Opaque))
                    .count();
                if visible > grapt_api::wire::WIRE_PRODUCTION_LIMITS.nested_items {
                    return unreadable_summary(&row.id, row.seq);
                }
            }
            let created = message
                .opened
                .as_ref()
                .ok_or(HistoryIndexError::MissingOpening)?
                .created_ms;
            let mut time = json!({"created":created as f64});
            if let Some(position) = &message.terminal_committed {
                let completed = message
                    .completed_at
                    .map_or(position.created_ms, |at| at.as_millis());
                time["completed"] = json!(completed as f64);
            }
            Ok(json!({"id":row.id,"type":"assistant","time":time}))
        }
    }
}
