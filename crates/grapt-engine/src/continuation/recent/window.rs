//! SC-REL-10: a recent window past its materialization budget is read from
//! a later exchange opening, publishing the value the whole window gives.
use std::collections::HashMap;

use grapt_session::inbox::Inbox;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::write::EventStore;
use grapt_types::SessionId;

use super::{
    charge_recent, conversation_entries, estimate_tokens, join_entry_units, publish, select_recent,
    walk_split, RecentProjectionError, KEEP_TOKENS, MAX_RECENT_ID_BYTES, MAX_RECENT_WINDOW_ROWS,
};
use crate::continuation::rows::MAX_CONTEXT_BYTES;
use crate::continuation::tool_outputs::ToolOutputFormatHost;

/// The public recent value of the window [from, head], read whole when it
/// fits. Past the budget the read starts at the earliest promoted user
/// input that fits instead: the published half is the same as long as its
/// split falls after that start, and otherwise the latest exchange alone
/// overflows, which is refused rather than truncated.
pub fn window_recent<S: grapt_session::inbox::ExposedStore>(
    inbox: &Inbox<S>,
    artifacts: &FilesystemArtifactStore,
    host: &dyn ToolOutputFormatHost,
    session: &SessionId,
    from: u64,
    head: u64,
    previous_recent: &[u16],
) -> Result<Vec<u16>, RecentProjectionError> {
    match conversation_entries(inbox, artifacts, host, session, from, head) {
        Ok(entries) => return Ok(select_recent(&entries, KEEP_TOKENS, previous_recent)?.public),
        Err(error) if error.is_capacity() => {}
        Err(error) => return Err(error.into()),
    }
    let starts = user_inputs_after(inbox.store(), session, from, head)?;
    // Fitting is monotone in the start: a later one reads a subset.
    let (mut low, mut high) = (0, starts.len());
    let mut fitted = None;
    while low < high {
        let middle = low + (high - low) / 2;
        match conversation_entries(inbox, artifacts, host, session, starts[middle], head) {
            Ok(entries) => {
                fitted = Some(entries);
                high = middle;
            }
            Err(error) if error.is_capacity() => low = middle + 1,
            Err(error) => return Err(error.into()),
        }
    }
    // The window opens on a user input, so a pullback stops there at the
    // latest. Only a walk that keeps every entry could have gone further
    // back into what was not read.
    let entries = fitted
        .filter(|entries| {
            entries
                .iter()
                .map(|entry| estimate_tokens(&entry.text))
                .fold(0u64, u64::saturating_add)
                > KEEP_TOKENS
        })
        .ok_or(RecentProjectionError::LatestExchangeTooLarge)?;
    // The unread history before the start is a nonempty head, so neither
    // the latest-user rule nor the summarize-recent branch applies.
    publish(&join_entry_units(
        &entries[walk_split(&entries, KEEP_TOKENS)..],
    ))
}

/// The visible user promoted inputs in (from, head], in sequence order:
/// the exchange openings a bounded window may start at.
pub fn user_inputs_after(
    store: &EventStore,
    session: &SessionId,
    from: u64,
    head: u64,
) -> Result<Vec<u64>, RecentProjectionError> {
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(store.connection(), session)
            .map_err(RecentProjectionError::UnreadableVisibility)?
            .sql("seq");
    let from = i64::try_from(from).map_err(RecentProjectionError::StartOutOfRange)?;
    let head = i64::try_from(head).map_err(RecentProjectionError::HeadOutOfRange)?;
    let range = WindowRange {
        store,
        session,
        visible: &visible,
        from,
        head,
    };
    let starts = range.promoted_user_inputs()?;
    let rows = range.exchange_rows()?;
    exchange_openings(starts, exchange_spans(rows))
}

/// The visible sequence range (from, head] of one Session's window.
struct WindowRange<'a> {
    store: &'a EventStore,
    session: &'a SessionId,
    visible: &'a str,
    from: i64,
    head: i64,
}

/// One response event's sequence, type and the identities it names.
struct ExchangeRow {
    seq: i64,
    kind: String,
    message: Option<String>,
    call: Option<String>,
}

impl WindowRange<'_> {
    /// Every visible user promoted input in the range, bounded.
    fn promoted_user_inputs(&self) -> Result<Vec<u64>, RecentProjectionError> {
        let visible = self.visible;
        let mut statement = self
            .store
            .connection()
            .prepare(&format!(
                "SELECT seq FROM session_message
             WHERE session_id = ?1 AND type = 'user' AND {visible} AND seq > ?2 AND seq <= ?3
             ORDER BY seq ASC LIMIT {}",
                MAX_RECENT_WINDOW_ROWS + 1
            ))
            .map_err(RecentProjectionError::Sqlite)?;
        let starts = statement
            .query_map((self.session.as_str(), self.from, self.head), |row| {
                row.get::<_, i64>(0)
            })
            .map_err(RecentProjectionError::Sqlite)?
            .map(|seq| {
                let seq = seq.map_err(RecentProjectionError::Sqlite)?;
                u64::try_from(seq)
                    .map_err(|source| RecentProjectionError::NegativeUserSequence { seq, source })
            })
            .collect::<Result<Vec<_>, RecentProjectionError>>()?;
        if starts.len() > MAX_RECENT_WINDOW_ROWS {
            return Err(RecentProjectionError::UserRowBound);
        }
        Ok(starts)
    }

    /// The response rows whose spans can hold an input inside an exchange.
    fn exchange_rows(&self) -> Result<Vec<ExchangeRow>, RecentProjectionError> {
        // An input promoted while a response was still open (its message had
        // more content, or a call its terminal, after the input) is inside that
        // exchange: a window starting there would hold half of it.
        // The identities are DB-controlled text: each is measured before it is
        // fetched, and what is fetched is charged against the context budget.
        let visible = self.visible;
        let terminal = grapt_store::stored_terminal::bounded_column("data");
        let mut statement = self
            .store
            .connection()
            .prepare(&format!(
                "SELECT seq, type, length(CAST(message AS BLOB)), CASE WHEN length(CAST(message AS BLOB)) <= {MAX_RECENT_ID_BYTES} THEN message END,
                    length(CAST(call AS BLOB)), CASE WHEN length(CAST(call AS BLOB)) <= {MAX_RECENT_ID_BYTES} THEN call END,
                    terminal
             FROM (SELECT seq, type,
                          -- A terminal's identity comes from its decoded fact
                          -- (`StoredTerminal`), never from its raw fields.
                          CASE WHEN type != 'session.tool.terminal.1'
                               THEN json_extract(data, '$.message') END AS message,
                          CASE WHEN type != 'session.tool.terminal.1'
                               THEN COALESCE(json_extract(data, '$.item.call'),
                                             json_extract(data, '$.call')) END AS call,
                          CASE WHEN type = 'session.tool.terminal.1'
                               THEN {terminal} END AS terminal
                   FROM event
                   WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND {visible}
                   AND seq > ?2 AND seq <= ?3 AND json_valid(data)
                   AND type IN ('session.assistant-message.opened.1',
                                'session.assistant-message.opened.2',
                                'session.content.appended.1', 'session.tool.terminal.1')
                   ORDER BY seq ASC LIMIT {})",
                MAX_RECENT_WINDOW_ROWS + 1
            ))
            .map_err(RecentProjectionError::Sqlite)?;
        let mut rows = Vec::new();
        let mut budget = MAX_CONTEXT_BYTES;
        let mut cursor = statement
            .query((self.session.as_str(), self.from, self.head))
            .map_err(RecentProjectionError::Sqlite)?;
        while let Some(row) = cursor.next().map_err(RecentProjectionError::Sqlite)? {
            if rows.len() == MAX_RECENT_WINDOW_ROWS {
                return Err(RecentProjectionError::ExchangeRowBound);
            }
            rows.push(exchange_row(row, &mut budget)?);
        }
        Ok(rows)
    }
}

/// Decode one exchange row, charging each fetched identity to `budget`.
fn exchange_row(
    row: &rusqlite::Row<'_>,
    budget: &mut usize,
) -> Result<ExchangeRow, RecentProjectionError> {
    let mut identity =
        |length: usize, value: usize| -> Result<Option<String>, RecentProjectionError> {
            let length: Option<i64> = row.get(length).map_err(RecentProjectionError::Sqlite)?;
            let Some(length) = length else {
                return Ok(None);
            };
            if length > MAX_RECENT_ID_BYTES as i64 {
                return Err(RecentProjectionError::ExchangeIdentityBound);
            }
            charge_recent(
                budget,
                usize::try_from(length).map_err(RecentProjectionError::NegativeIdentityLength)?,
                "recent exchange identities exceed the request context bound",
            )?;
            row.get(value).map_err(RecentProjectionError::Sqlite)
        };
    let (message, mut call) = (identity(2, 3)?, identity(4, 5)?);
    // An unreadable or oversized terminal names no call.
    let terminal = grapt_store::stored_terminal::classify_optional(row, 6)
        .map_err(RecentProjectionError::Sqlite)?;
    if let Some(StoredTerminal::Readable(fact)) = terminal {
        let named = fact.call().as_str();
        charge_recent(
            budget,
            named.len(),
            "recent exchange identities exceed the request context bound",
        )?;
        call = Some(named.to_owned());
    }
    Ok(ExchangeRow {
        seq: row
            .get::<_, i64>(0)
            .map_err(RecentProjectionError::Sqlite)?,
        kind: row
            .get::<_, String>(1)
            .map_err(RecentProjectionError::Sqlite)?,
        message,
        call,
    })
}

/// Each message spans its opening to its last content, and each call its
/// content to its terminal.
fn exchange_spans(rows: Vec<ExchangeRow>) -> HashMap<(bool, String), (i64, i64)> {
    let mut spans: HashMap<(bool, String), (i64, i64)> = HashMap::new();
    for ExchangeRow {
        seq,
        kind,
        message,
        call,
    } in rows
    {
        let terminal = kind == "session.tool.terminal.1";
        if let Some(message) = message.filter(|_| !terminal) {
            spans.entry((false, message)).or_insert((seq, seq)).1 = seq;
        }
        if let Some(call) = call.filter(|_| terminal || kind == "session.content.appended.1") {
            spans.entry((true, call)).or_insert((seq, seq)).1 = seq;
        }
    }
    spans
}

/// The starts that fall inside no open message or call span.
fn exchange_openings(
    starts: Vec<u64>,
    spans: HashMap<(bool, String), (i64, i64)>,
) -> Result<Vec<u64>, RecentProjectionError> {
    let mut inside = vec![0i64; starts.len() + 1];
    for (opened, closed) in spans.into_values() {
        let (Ok(opened), Ok(closed)) = (u64::try_from(opened), u64::try_from(closed)) else {
            return Err(RecentProjectionError::NegativeExchangeSequence);
        };
        let first = starts.partition_point(|start| *start <= opened);
        let last = starts.partition_point(|start| *start <= closed);
        if first < last {
            inside[first] += 1;
            inside[last] -= 1;
        }
    }
    let mut depth = 0i64;
    Ok(starts
        .into_iter()
        .zip(inside)
        .filter_map(|(start, change)| {
            depth += change;
            (depth == 0).then_some(start)
        })
        .collect())
}
