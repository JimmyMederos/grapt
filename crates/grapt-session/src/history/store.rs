//! Bounded reads of the durable Session history.
use super::fold::{stored::assemble_history, MessageHistory};
use super::kinds::{classify_row, OWNED_KINDS, REQUEST_CACHE_KIND, REQUEST_CACHE_KIND_V2};
use super::model::{SessionToolCallPage, MAX_TOOL_CALL_PAGE_ROWS};
use super::omission::{HistoryOmission, HistoryOmissionClass};
use super::read_contract::{
    HistoryReadError, CALL_BATCH_SIZE, MAX_HISTORY_DATA_BYTES, MAX_HISTORY_ROWS,
};
use grapt_store::history_visibility::{HistoryVisibility, VisibilityError};
use grapt_types::{SessionId, ToolCallId};
mod call_pages;
mod message;
mod usage;
type ToolCallPages = Vec<Result<SessionToolCallPage, HistoryReadError>>;
/// The bounded durable read that feeds [`MessageHistory`].
///
/// It lives here, beside the fold, rather than in the runtime crate that calls
/// it. The runtime owns the session supervisor, the inbox drain and step
/// scheduling — the crate-graph amendment says so in those words — and a SQL
/// statement against the Session aggregate in that crate would be a Session
/// read written outside the crate that owns Session reads.
#[derive(Debug)]
pub struct SessionHistoryStore<'a> {
    conn: &'a rusqlite::Connection,
}

impl<'a> SessionHistoryStore<'a> {
    pub fn over(store: &'a grapt_store::EventStore) -> Self {
        Self {
            conn: store.connection(),
        }
    }

    pub fn new(conn: &'a rusqlite::Connection) -> Self {
        Self { conn }
    }

    /// Read only the typed tool-call rows this continuation owns.
    ///
    /// This is deliberately not implemented by folding the Session's first
    /// 5,000 rows and counting tool items afterwards. A long conversation can
    /// have few tool calls, and the continuation owner must pay only for its
    /// own bounded page. Malformed or unclassifiable content rows are included
    /// in the probe and refused rather than disappearing behind the SQL
    /// predicate.
    pub fn tool_call_page(
        &self,
        session: &SessionId,
    ) -> Result<SessionToolCallPage, HistoryReadError> {
        self.tool_call_page_at(session, i64::MIN, None, None, MAX_TOOL_CALL_PAGE_ROWS, None)
    }

    /// Inclusive retained-history cut; the caller validates its committed descriptor.
    pub fn tool_call_page_from(
        &self,
        session: &SessionId,
        from: grapt_types::EventSeq,
    ) -> Result<SessionToolCallPage, HistoryReadError> {
        let from = i64::try_from(from.value()).map_err(|_| HistoryReadError::Corrupt {
            session: session.as_str().to_owned(),
            seq: i64::MAX,
            kind: "history boundary".to_owned(),
            reason: "sequence exceeds SQLite range".to_owned(),
        })?;
        self.tool_call_page_at(session, from, None, None, MAX_TOOL_CALL_PAGE_ROWS, None)
    }

    /// Read tool calls in the half-open retained window `[from, until)`.
    pub fn tool_call_page_window_from(
        &self,
        session: &SessionId,
        from: grapt_types::EventSeq,
        until: grapt_types::EventSeq,
    ) -> Result<SessionToolCallPage, HistoryReadError> {
        let convert = |value: grapt_types::EventSeq, kind: &str| {
            i64::try_from(value.value()).map_err(|_| HistoryReadError::Corrupt {
                session: session.as_str().to_owned(),
                seq: i64::MAX,
                kind: kind.to_owned(),
                reason: "sequence exceeds SQLite range".to_owned(),
            })
        };
        self.tool_call_page_at(
            session,
            convert(from, "history boundary")?,
            Some(convert(until, "history window")?),
            None,
            MAX_TOOL_CALL_PAGE_ROWS,
            None,
        )
    }

    /// Read tool calls in the half-open retained window [from, until) under
    /// explicit bounds. The compaction window is exactly the range the
    /// 128-row page refuses; compaction is what makes it fit.
    pub fn tool_call_page_window_from_bounded(
        &self,
        session: &SessionId,
        from: grapt_types::EventSeq,
        until: grapt_types::EventSeq,
        max_rows: usize,
        max_data_bytes: usize,
    ) -> Result<SessionToolCallPage, HistoryReadError> {
        let convert = |value: grapt_types::EventSeq, kind: &str| {
            i64::try_from(value.value()).map_err(|_| HistoryReadError::Corrupt {
                session: session.as_str().to_owned(),
                seq: i64::MAX,
                kind: kind.to_owned(),
                reason: "sequence exceeds SQLite range".to_owned(),
            })
        };
        self.tool_call_page_at(
            session,
            convert(from, "history boundary")?,
            Some(convert(until, "history window")?),
            None,
            max_rows,
            Some(max_data_bytes),
        )
    }

    /// Read tool calls before `until` when no retained cut exists.
    pub fn tool_call_page_window(
        &self,
        session: &SessionId,
        until: grapt_types::EventSeq,
    ) -> Result<SessionToolCallPage, HistoryReadError> {
        let until = i64::try_from(until.value()).map_err(|_| HistoryReadError::Corrupt {
            session: session.as_str().to_owned(),
            seq: i64::MAX,
            kind: "history window".to_owned(),
            reason: "sequence exceeds SQLite range".to_owned(),
        })?;
        self.tool_call_page_at(
            session,
            i64::MIN,
            Some(until),
            None,
            MAX_TOOL_CALL_PAGE_ROWS,
            None,
        )
    }

    /// Read one tool's history independently of the retained transcript window.
    pub fn tool_call_page_for(
        &self,
        session: &SessionId,
        call: &ToolCallId,
    ) -> Result<SessionToolCallPage, HistoryReadError> {
        self.tool_call_page_at(
            session,
            i64::MIN,
            None,
            Some(call),
            MAX_TOOL_CALL_PAGE_ROWS,
            None,
        )
    }

    /// Whether any durable row of this Session already names `call`: a tool
    /// identity, a recorded call, a terminal or a nested child, rewound rows
    /// included. A provider may reuse an id it issued earlier; the durable
    /// identity must stay unique, so the attempt owner asks before taking it.
    pub fn call_recorded(
        &self,
        session: &SessionId,
        call: &ToolCallId,
    ) -> Result<bool, HistoryReadError> {
        self.conn
            .query_row(
                CALL_RECORDED_SQL,
                (session.as_str(), call.as_str()),
                |row| row.get(0),
            )
            .map_err(|source| HistoryReadError::Store {
                session: session.as_str().to_owned(),
                source,
            })
    }

    /// The recorded identities of every call id this Session recorded more
    /// than once, as `(call, seq)` in order: one row per recorded call, so a
    /// Session whose provider never reused an id reads nothing. Bounded like
    /// one tool-call page; past it the read refuses rather than truncating,
    /// since a partial list would pair calls with the wrong outputs. Only a
    /// Session written before attempts renamed a reused id holds any, and it
    /// refused every turn after its first, so it holds a handful at most.
    pub fn reused_calls(
        &self,
        session: &SessionId,
    ) -> Result<Vec<(ToolCallId, u64)>, HistoryReadError> {
        let store = |source| HistoryReadError::Store {
            session: session.as_str().to_owned(),
            source,
        };
        let limit = i64::try_from(MAX_TOOL_CALL_PAGE_ROWS.saturating_add(1)).unwrap_or(i64::MAX);
        let mut statement = self.conn.prepare(REUSED_CALLS_SQL).map_err(store)?;
        let rows = statement
            .query_map((session.as_str(), limit), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(store)?;
        let mut reused = Vec::new();
        for row in rows {
            let (call, seq) = row.map_err(store)?;
            let corrupt = |reason: &str| HistoryReadError::Corrupt {
                session: session.as_str().to_owned(),
                seq,
                kind: "session.tool.input.started".to_owned(),
                reason: reason.to_owned(),
            };
            let call = ToolCallId::new(call).ok_or_else(|| corrupt("an empty call id"))?;
            let seq = u64::try_from(seq).map_err(|_| corrupt("a negative sequence"))?;
            reused.push((call, seq));
        }
        if reused.len() > MAX_TOOL_CALL_PAGE_ROWS {
            return Err(HistoryReadError::ToolCallPageTooLong {
                session: session.as_str().to_owned(),
                limit: MAX_TOOL_CALL_PAGE_ROWS,
            });
        }
        Ok(reused)
    }

    /// Maximum number of exact tools in one ephemeral history batch.
    pub const CALL_BATCH_SIZE: usize = CALL_BATCH_SIZE;

    /// Read selected tools together, preserving each exact reader's page and
    /// refusal. `None` requests individual reads when the shared union exceeds
    /// one page or its byte allowance; it never means no matching calls.
    pub fn tool_call_pages_for(
        &self,
        session: &SessionId,
        calls: &[ToolCallId],
    ) -> Result<Option<ToolCallPages>, HistoryReadError> {
        call_pages::read(self.conn, session, calls)
    }

    fn tool_call_page_at(
        &self,
        session: &SessionId,
        from: i64,
        until: Option<i64>,
        call: Option<&ToolCallId>,
        max_rows: usize,
        max_data_bytes: Option<usize>,
    ) -> Result<SessionToolCallPage, HistoryReadError> {
        let store = |source| HistoryReadError::Store {
            session: session.as_str().to_owned(),
            source,
        };
        let select_data = match max_data_bytes {
            Some(limit) => {
                format!("CASE WHEN length(CAST(data AS BLOB)) <= {limit} THEN data ELSE NULL END")
            }
            None => "data".to_owned(),
        };
        let mut statement = self
            .conn
            .prepare(&call_pages::sql(
                &select_data,
                "= ?4",
                "",
                &visibility(self.conn, session)?.sql("seq"),
            ))
            .map_err(store)?;
        let probe = i64::try_from(max_rows.saturating_add(1)).unwrap_or(i64::MAX);
        let mapped = statement
            .query_map(
                rusqlite::params![
                    session.as_str(),
                    probe,
                    from,
                    call.map(ToolCallId::as_str),
                    until
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .map_err(store)?;
        let mut rows = Vec::new();
        for row in mapped {
            rows.push(row.map_err(store)?);
        }

        call_pages::assemble(session, rows, max_rows, max_data_bytes)
    }

    /// Folds this Session's durable rows into its message history.
    ///
    /// A log longer than [`MAX_HISTORY_ROWS`] is a typed refusal, never a
    /// silent truncation: a caller shown the first five thousand rows of a
    /// longer history would believe it had the whole transcript. Paging is a
    /// later contract; refusing is the truthful answer until it exists. The
    /// query reads one row MORE than the bound so "there are more" is
    /// OBSERVED rather than inferred from a full page.
    pub fn fold(&self, session: &SessionId) -> Result<MessageHistory, HistoryReadError> {
        self.fold_at(session, i64::MIN, None)
    }

    /// Inclusive retained-history cut. It must precede retained message openings;
    /// malformed selected history still follows the ordinary fold's refusals.
    pub fn fold_from(
        &self,
        session: &SessionId,
        from: grapt_types::EventSeq,
    ) -> Result<MessageHistory, HistoryReadError> {
        let from = i64::try_from(from.value()).map_err(|_| HistoryReadError::Corrupt {
            session: session.as_str().to_owned(),
            seq: i64::MAX,
            kind: "history boundary".to_owned(),
            reason: "sequence exceeds SQLite range".to_owned(),
        })?;
        self.fold_at(session, from, None)
    }

    /// Fold a half-open retained window `[from, until)`.
    pub fn fold_window_from(
        &self,
        session: &SessionId,
        from: grapt_types::EventSeq,
        until: grapt_types::EventSeq,
    ) -> Result<MessageHistory, HistoryReadError> {
        let convert = |value: grapt_types::EventSeq, kind: &str| {
            i64::try_from(value.value()).map_err(|_| HistoryReadError::Corrupt {
                session: session.as_str().to_owned(),
                seq: i64::MAX,
                kind: kind.to_owned(),
                reason: "sequence exceeds SQLite range".to_owned(),
            })
        };
        self.fold_at(
            session,
            convert(from, "history boundary")?,
            Some(convert(until, "history window")?),
        )
    }

    /// Fold a half-open retained window [from, until) under explicit bounds.
    ///
    /// The compaction window is exactly the range the page fold's
    /// [MAX_HISTORY_ROWS] bound refuses; compaction is what makes it fit, so
    /// the windowed read takes its bounds as data instead of inheriting the
    /// page's.
    pub fn fold_window_from_bounded(
        &self,
        session: &SessionId,
        from: grapt_types::EventSeq,
        until: grapt_types::EventSeq,
        max_rows: usize,
        max_data_bytes: usize,
    ) -> Result<MessageHistory, HistoryReadError> {
        let convert = |value: grapt_types::EventSeq, kind: &str| {
            i64::try_from(value.value()).map_err(|_| HistoryReadError::Corrupt {
                session: session.as_str().to_owned(),
                seq: i64::MAX,
                kind: kind.to_owned(),
                reason: "sequence exceeds SQLite range".to_owned(),
            })
        };
        let from = convert(from, "history boundary")?;
        let until = convert(until, "history window")?;
        self.fold_bounded_at(session, from, Some(until), max_rows, max_data_bytes)
    }

    /// Fold the whole visible history under explicit bounds.
    ///
    /// For readers that need a lifetime answer but not a transcript page, so
    /// the page fold's [MAX_HISTORY_ROWS] bound is the wrong one. A session
    /// past `max_rows` or `max_data_bytes` is still a typed refusal, never a
    /// truncated answer.
    pub fn fold_bounded(
        &self,
        session: &SessionId,
        max_rows: usize,
        max_data_bytes: usize,
    ) -> Result<MessageHistory, HistoryReadError> {
        self.fold_bounded_at(session, i64::MIN, None, max_rows, max_data_bytes)
    }

    /// The owned rows in `(after, through]` this store cannot read, one per
    /// row, so a paged reader can mark the gap its page spans without folding
    /// a lifetime transcript.
    ///
    /// The same classification the fold uses decides what is an omission, so
    /// the marker and the fold cannot disagree.
    ///
    /// Bounded on three axes across the WHOLE scan, not per page: payload bytes,
    /// inspected rows (which bounds the gap records, since each comes from one
    /// row) and the page size of the statement. A cell's byte charge is read
    /// from SQLite's own length BEFORE the cell is copied into Rust, so a page
    /// of 64 MiB cells cannot be materialized before the first refusal; a
    /// withheld cell charges its real stored length instead of zero. A span
    /// past a bound refuses with its bound named — a shorter gap list reported
    /// as the whole truth is exactly what this scan exists to prevent.
    ///
    /// The caller holds the inbox lock for this whole call. What keeps one poll
    /// small is these bounds and the statement's own cursor, which holds one
    /// page of rows at a time; dropping the statement does not release a Rust
    /// guard the caller still owns.
    ///
    /// A stored coordinate below zero refuses: it cannot locate a row, and
    /// reporting it at zero would place a corrupt fact at the head of the
    /// session. Its payload is never inspected.
    pub fn omissions_between(
        &self,
        session: &SessionId,
        after: Option<u64>,
        through: u64,
    ) -> Result<Vec<HistoryOmission>, HistoryReadError> {
        let store = |source| HistoryReadError::Store {
            session: session.as_str().to_owned(),
            source,
        };
        let visible = visibility(self.conn, session)?.sql("seq");
        let kinds = OWNED_KINDS
            .iter()
            .map(|kind| format!("(type='{kind}' OR type GLOB '{kind}.*')"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let mut cursor = after
            .map(|after| i64::try_from(after).unwrap_or(i64::MAX))
            .unwrap_or(i64::MIN);
        let through = i64::try_from(through).map_err(|_| HistoryReadError::Corrupt {
            session: session.as_str().to_owned(),
            seq: i64::MAX,
            kind: "history window".to_owned(),
            reason: "sequence exceeds SQLite range".to_owned(),
        })?;
        let mut omissions = Vec::new();
        let mut scanned_bytes = 0usize;
        let mut scanned_rows = 0usize;
        loop {
            // `seq > ?2 AND seq <= ?3` with a strictly rising cursor is one
            // page of the range; the loop ends when a page comes back short.
            // The stored length rides along so it can be charged before the
            // payload is copied, and an oversized cell is never selected at all.
            let mut statement = self
                .conn
                .prepare(&format!(
                    "SELECT seq, type,
                            length(CAST(data AS BLOB)),
                            CASE WHEN length(CAST(data AS BLOB)) <= {MAX_HISTORY_DATA_BYTES}
                                 THEN data END
                     FROM event
                     WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND {visible}
                       AND seq > ?2 AND seq <= ?3 AND ({kinds})
                     ORDER BY seq LIMIT ?4"
                ))
                .map_err(store)?;
            let probe = i64::try_from(OMISSION_SCAN_BATCH.saturating_add(1)).unwrap_or(i64::MAX);
            let mut rows = statement
                .query(rusqlite::params![session.as_str(), cursor, through, probe])
                .map_err(store)?;
            let mut page_rows = 0usize;
            let mut last = cursor;
            while let Some(row) = rows.next().map_err(store)? {
                let seq = row.get::<_, i64>(0).map_err(store)?;
                let versioned = row.get::<_, String>(1).map_err(store)?;
                let stored_bytes = row.get::<_, Option<i64>>(2).map_err(store)?;
                page_rows = page_rows.saturating_add(1);
                last = seq;
                // Charge the row and its stored bytes BEFORE copying the
                // payload: the length column costs no copy, the cell below
                // does.
                scanned_rows = scanned_rows.saturating_add(1);
                if scanned_rows > MAX_HISTORY_ROWS {
                    return Err(HistoryReadError::WindowTooLong {
                        session: session.as_str().to_owned(),
                        limit: MAX_HISTORY_ROWS,
                    });
                }
                scanned_bytes = scanned_bytes.saturating_add(
                    usize::try_from(stored_bytes.unwrap_or(0)).unwrap_or(usize::MAX),
                );
                if scanned_bytes > MAX_OMISSION_SCAN_BYTES {
                    return Err(HistoryReadError::WindowDataTooLong {
                        session: session.as_str().to_owned(),
                        limit: MAX_OMISSION_SCAN_BYTES,
                    });
                }
                let located = u64::try_from(seq).map_err(|_| HistoryReadError::Corrupt {
                    session: session.as_str().to_owned(),
                    seq,
                    kind: versioned.clone(),
                    reason: format!("the stored sequence is {seq}"),
                })?;
                // The CASE above already withheld a cell over the per-cell
                // bound, so this copy is the one the charge above paid for.
                let data = row.get::<_, Option<String>>(3).map_err(store)?;
                if let Some(gap) = omission_of_row(located, &versioned, data.as_deref()) {
                    omissions.push(gap);
                }
            }
            drop(rows);
            drop(statement);
            if page_rows < OMISSION_SCAN_BATCH {
                break;
            }
            if last <= cursor {
                return Err(HistoryReadError::Corrupt {
                    session: session.as_str().to_owned(),
                    seq: last,
                    kind: "history window".to_owned(),
                    reason: "the gap scan did not advance".to_owned(),
                });
            }
            cursor = last;
        }
        omissions.sort_by_key(|omission| omission.seq);
        Ok(omissions)
    }

    /// Commit time of this Session's newest visible durable event.
    ///
    /// One indexed read, never a fold: the `updated` a Session row can still
    /// state truthfully when its lifetime metrics exceed their bound.
    pub fn newest_commit_ms(&self, session: &SessionId) -> Result<Option<i64>, HistoryReadError> {
        let store = |source| HistoryReadError::Store {
            session: session.as_str().to_owned(),
            source,
        };
        let visible = visibility(self.conn, session)?.sql("seq");
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT created FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND {visible}
                 ORDER BY seq DESC LIMIT 1",
            ))
            .map_err(store)?;
        let mut rows = statement.query([session.as_str()]).map_err(store)?;
        match rows.next().map_err(store)? {
            Some(row) => row.get(0).map(Some).map_err(store),
            None => Ok(None),
        }
    }

    fn fold_bounded_at(
        &self,
        session: &SessionId,
        from: i64,
        until: Option<i64>,
        max_rows: usize,
        max_data_bytes: usize,
    ) -> Result<MessageHistory, HistoryReadError> {
        let store = |source| HistoryReadError::Store {
            session: session.as_str().to_owned(),
            source,
        };
        let visible = visibility(self.conn, session)?.sql("seq");
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT id, seq, created, type,
                        CASE WHEN type IN ('{REQUEST_CACHE_KIND}', '{REQUEST_CACHE_KIND_V2}') THEN NULL
                             WHEN length(CAST(data AS BLOB)) <= {max_data_bytes} THEN data ELSE NULL END,
                        CASE WHEN type IN ('{REQUEST_CACHE_KIND}', '{REQUEST_CACHE_KIND_V2}') THEN 0
                             ELSE length(CAST(data AS BLOB)) END FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND {visible}
                   AND (seq >= ?3 OR seq < 0) AND (?4 IS NULL OR seq < ?4)
                 ORDER BY seq LIMIT ?2",
            ))
            .map_err(store)?;
        let probe = i64::try_from(max_rows.saturating_add(1)).unwrap_or(i64::MAX);
        let mapped = statement
            .query_map(
                rusqlite::params![session.as_str(), probe, from, until],
                |row| {
                    Ok((
                        (
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ),
                        row.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    ))
                },
            )
            .map_err(store)?;
        // Charge materialized payloads as rows arrive, before holding more
        // than the byte bound. Operational diagnostics retain their row charge.
        let mut rows = Vec::new();
        let mut data_bytes = 0usize;
        for row in mapped {
            let (row, stored_bytes) = row.map_err(store)?;
            data_bytes =
                data_bytes.saturating_add(usize::try_from(stored_bytes).unwrap_or(usize::MAX));
            if data_bytes > max_data_bytes {
                return Err(HistoryReadError::WindowDataTooLong {
                    session: session.as_str().to_owned(),
                    limit: max_data_bytes,
                });
            }
            rows.push(row);
        }
        if rows.len() > max_rows {
            return Err(HistoryReadError::WindowTooLong {
                session: session.as_str().to_owned(),
                limit: max_rows,
            });
        }
        assemble_history(session, &rows, Some(max_data_bytes))
    }

    /// Fold rows before `until` when no retained cut exists.
    pub fn fold_window(
        &self,
        session: &SessionId,
        until: grapt_types::EventSeq,
    ) -> Result<MessageHistory, HistoryReadError> {
        let until = i64::try_from(until.value()).map_err(|_| HistoryReadError::Corrupt {
            session: session.as_str().to_owned(),
            seq: i64::MAX,
            kind: "history window".to_owned(),
            reason: "sequence exceeds SQLite range".to_owned(),
        })?;
        self.fold_at(session, i64::MIN, Some(until))
    }

    fn fold_at(
        &self,
        session: &SessionId,
        from: i64,
        until: Option<i64>,
    ) -> Result<MessageHistory, HistoryReadError> {
        let store = |source| HistoryReadError::Store {
            session: session.as_str().to_owned(),
            source,
        };
        let visible = visibility(self.conn, session)?.sql("seq");
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT id, seq, created, type,
                        CASE WHEN type IN ('{REQUEST_CACHE_KIND}', '{REQUEST_CACHE_KIND_V2}') THEN ''
                             WHEN length(CAST(data AS BLOB)) <= {MAX_HISTORY_DATA_BYTES} THEN data ELSE NULL END,
                        CASE WHEN type IN ('{REQUEST_CACHE_KIND}', '{REQUEST_CACHE_KIND_V2}') THEN 0
                             ELSE length(CAST(data AS BLOB)) END FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND {visible} AND (seq >= ?3 OR seq < 0)
                 AND (?4 IS NULL OR seq < ?4)
                 ORDER BY seq LIMIT ?2",
            ))
            .map_err(store)?;
        let probe = i64::try_from(MAX_HISTORY_ROWS.saturating_add(1)).unwrap_or(i64::MAX);
        let mapped = statement
            .query_map(
                rusqlite::params![session.as_str(), probe, from, until],
                |row| {
                    let stored_bytes = row.get::<_, Option<i64>>(5)?;
                    // A cell past the bound by itself is never fetched. A NULL
                    // cell has no length and is read as text, so it still
                    // refuses as the conversion error it always was.
                    let data = match stored_bytes {
                        Some(bytes)
                            if usize::try_from(bytes)
                                .map_or(true, |bytes| bytes > MAX_HISTORY_DATA_BYTES) =>
                        {
                            None
                        }
                        _ => Some(row.get::<_, String>(4)?),
                    };
                    Ok((
                        (
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                            data,
                        ),
                        stored_bytes.unwrap_or(0),
                    ))
                },
            )
            .map_err(store)?;
        // Charged at each row's stored length as it arrives, as the bounded
        // fold does, so the page fold never holds more than its byte bound.
        let mut rows = Vec::new();
        let mut data_bytes = 0usize;
        for row in mapped {
            let (row, stored_bytes) = row.map_err(store)?;
            data_bytes =
                data_bytes.saturating_add(usize::try_from(stored_bytes).unwrap_or(usize::MAX));
            if data_bytes > MAX_HISTORY_DATA_BYTES {
                return Err(HistoryReadError::WindowDataTooLong {
                    session: session.as_str().to_owned(),
                    limit: MAX_HISTORY_DATA_BYTES,
                });
            }
            rows.push(row);
        }
        if rows.len() > MAX_HISTORY_ROWS {
            return Err(HistoryReadError::TooLong {
                session: session.as_str().to_owned(),
            });
        }
        assemble_history(session, &rows, None)
    }
}

/// Any row of the Session that names a tool call identity. Invalid JSON never
/// matches here; the history readers report it where they decode it.
const CALL_RECORDED_SQL: &str = "SELECT EXISTS (SELECT 1 FROM event
     WHERE aggregate_family = 'session' AND aggregate_id = ?1
       AND type IN ('session.tool.input.started.1', 'session.tool.input.started.2',
                    'session.content.appended.1', 'session.tool.terminal.1',
                    'session.tool.nested.started.1')
       AND CASE WHEN json_valid(data) = 0 THEN 0
                WHEN type LIKE 'session.tool.input.started.%'
                  THEN json_extract(data, '$.callID') IS ?2
                WHEN type = 'session.content.appended.1'
                  THEN json_extract(data, '$.item.call') IS ?2
                ELSE json_extract(data, '$.call') IS ?2
           END)";

/// Each tool identity row whose call id more than one identity row names.
const REUSED_CALLS_SQL: &str = "WITH named AS (
       SELECT seq, json_extract(data, '$.callID') AS call FROM event
        WHERE aggregate_family = 'session' AND aggregate_id = ?1
          AND type IN ('session.tool.input.started.1', 'session.tool.input.started.2')
          AND json_valid(data) = 1 AND json_type(data, '$.callID') = 'text')
     SELECT call, seq FROM named
      WHERE call IN (SELECT call FROM named GROUP BY call HAVING COUNT(*) > 1)
      ORDER BY call, seq LIMIT ?2";

/// Owned rows one gap-scan page reads, so a wide span costs memory in
/// proportion to the gaps it reports, never to the rows it visits.
pub(crate) const OMISSION_SCAN_BATCH: usize = 256;

/// Payload bytes one whole gap scan may read, summed across its pages.
///
/// The per-row cell bound alone is not enough: a span can contain arbitrarily
/// many owned rows, so the scan needs an aggregate bound as well or it would
/// still walk a lifetime transcript on one poll.
pub(crate) const MAX_OMISSION_SCAN_BYTES: usize = 16 * 1024 * 1024;

/// One row's gap, if it has one: the whole-scan decision for a located row.
///
/// A withheld cell is named without decoding it, an unparsable kind or version
/// is named unclassified, and a payload that does not decode is named only
/// after the fold's own dispatch says so. A row that is not owned, or whose
/// payload a plain fold would accept, is not a gap.
pub(crate) fn omission_of_row(
    seq: u64,
    versioned: &str,
    data: Option<&str>,
) -> Option<HistoryOmission> {
    let Some(data) = data else {
        return Some(HistoryOmission {
            seq,
            kind: versioned.to_owned(),
            class: HistoryOmissionClass::Oversized,
            detail: format!("the stored data exceeds the {MAX_HISTORY_DATA_BYTES}-byte read bound"),
        });
    };
    let row = match classify_row(versioned, i64::try_from(seq).unwrap_or(i64::MAX), data) {
        Ok(Some(row)) => row,
        Ok(None) => return None,
        Err((kind, detail)) => {
            return Some(HistoryOmission {
                seq,
                kind,
                class: HistoryOmissionClass::Unclassified,
                detail: detail.to_string(),
            })
        }
    };
    if MessageHistory::payload_is_readable(row.name, row.version, &row.value) {
        return None;
    }
    Some(HistoryOmission {
        seq,
        kind: row.name.to_owned(),
        class: HistoryOmissionClass::Undecodable,
        detail: format!(
            "the stored {} payload does not decode at version {}",
            row.name, row.version
        ),
    })
}

fn visibility(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<HistoryVisibility, HistoryReadError> {
    HistoryVisibility::read(connection, session).map_err(|error| match error {
        VisibilityError::Store(source) => HistoryReadError::Store {
            session: session.as_str().to_owned(),
            source,
        },
        other => HistoryReadError::Visibility(other),
    })
}
