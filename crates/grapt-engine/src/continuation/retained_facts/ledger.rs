//! The retained terminal window and the visibility used for its call details.
use super::RetainedFactsError;
use crate::continuation::rows::{BoundedWindow, WindowError, MAX_CONTINUATION_ROWS};
use crate::continuation::tool_history::{ToolRowsError, ToolWindow};
use crate::continuation::tool_outputs::ToolOutputFormatHost;
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_store::event::session_tool_terminal::{StoredTerminal, ToolTerminalFact};
use grapt_store::history_visibility::HistoryVisibility;
use grapt_store::EventStore;
use grapt_types::{EventSeq, SessionId, ToolCallId};

pub(in crate::continuation) struct TerminalWindow {
    pub(in crate::continuation) rows: Vec<(u64, ToolTerminalFact)>,
    pub(in crate::continuation) visibility: HistoryVisibility,
    cut: EventSeq,
}

impl TerminalWindow {
    pub(super) fn bounds(&self) -> BoundedWindow {
        BoundedWindow {
            from: None,
            until: Some(self.cut),
            max_rows: MAX_CONTINUATION_ROWS,
        }
    }

    pub(in crate::continuation) fn targets(&self, limit: usize) -> Vec<ToolCallId> {
        self.rows
            .iter()
            .take(limit)
            .map(|(_, fact)| fact.call().clone())
            .collect()
    }

    pub(in crate::continuation) fn reader<'a>(
        &self,
        store: &'a EventStore,
        session: &'a SessionId,
        artifacts: &'a FilesystemArtifactStore,
        host: &'a dyn ToolOutputFormatHost,
    ) -> Result<ToolWindow<'a>, RetainedFactsError> {
        ToolWindow::read(store.into(), session, artifacts, host, self.bounds())
            .map_err(ToolRowsError::from)
            .map_err(WindowError::from)
            .map_err(RetainedFactsError::from)
    }
}

// Bound both the number and size of rows in SQLite's in-memory join index.
// Nested starts count even outside the visible terminal window. A NULL sequence
// signals overflow before any terminals are read, never a partial exclusion set.
pub(super) const MAX_NESTED_ROWS: usize = 128;
pub(super) const MAX_NESTED_BYTES: usize = 4096;

pub(super) fn sql(visible: &str) -> String {
    let probe = MAX_NESTED_ROWS + 1;
    let page = terminal_page(
        visible,
        "LEFT JOIN nested n
           ON n.attempt = CASE WHEN json_valid(e.data) THEN json_extract(e.data, '$.attempt') END
          AND n.call = CASE WHEN json_valid(e.data) THEN json_extract(e.data, '$.call') END",
        "n.attempt IS NULL AND NOT EXISTS (SELECT 1 FROM overflow)",
    );
    format!(
        "WITH nested AS MATERIALIZED (
             SELECT length(CAST(data AS BLOB)) AS bytes,
                 CASE WHEN length(CAST(data AS BLOB)) <= {MAX_NESTED_BYTES} AND json_valid(data)
                      THEN json_extract(data, '$.attempt') END AS attempt,
                 CASE WHEN length(CAST(data AS BLOB)) <= {MAX_NESTED_BYTES} AND json_valid(data)
                      THEN json_extract(data, '$.call') END AS call
             FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
               AND type = 'session.tool.nested.started.1' LIMIT {probe}),
         overflow AS (SELECT count(*) FROM nested
                      HAVING count(*) > {MAX_NESTED_ROWS} OR max(bytes) > {MAX_NESTED_BYTES})
         SELECT NULL, NULL FROM overflow
         UNION ALL SELECT * FROM ({page})"
    )
}

// On overflow, scan nested starts for each candidate without materializing them.
fn exact_sql(visible: &str) -> String {
    terminal_page(
        visible,
        "",
        "NOT EXISTS (SELECT 1 FROM event n WHERE n.aggregate_family = 'session'
             AND n.aggregate_id = e.aggregate_id AND n.type = 'session.tool.nested.started.1'
             AND json_valid(n.data) AND json_valid(e.data)
             AND json_extract(n.data, '$.attempt') = json_extract(e.data, '$.attempt')
             AND json_extract(n.data, '$.call') = json_extract(e.data, '$.call'))",
    )
}

// Invalid terminals still consume a LIMIT slot on both paths.
fn terminal_page(visible: &str, join: &str, predicate: &str) -> String {
    let data = grapt_store::stored_terminal::bounded_column("e.data");
    format!(
        "SELECT e.seq, {data} FROM event e {join}
         WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1
           AND e.type = 'session.tool.terminal.1' AND e.seq > ?4 AND e.seq < ?2
           AND {visible} AND {predicate}
         ORDER BY e.seq DESC LIMIT ?3"
    )
}

/// The newest model-visible tool terminals in `(after, until)`, newest first,
/// at most `limit`. Nested CodeMode effects are their parent call's business,
/// as elsewhere in continuation, and rewound calls are excluded.
pub(in crate::continuation) fn model_terminals(
    store: &EventStore,
    session: &SessionId,
    after: Option<EventSeq>,
    until: EventSeq,
    limit: usize,
) -> Result<TerminalWindow, RetainedFactsError> {
    let after = after
        .map(|after| i64::try_from(after.value()))
        .transpose()
        .map_err(RetainedFactsError::WindowOutOfRange)?
        .unwrap_or(-1);
    let cut = until;
    let until = i64::try_from(until.value()).map_err(RetainedFactsError::CutOutOfRange)?;
    let limit = i64::try_from(limit).map_err(RetainedFactsError::LedgerBoundOutOfRange)?;
    let visibility = HistoryVisibility::read(store.connection(), session)?;
    let visible = visibility.sql("e.seq");
    let params = (session.as_str(), until, limit, after);
    let prepare = |query: &str| {
        store
            .connection()
            .prepare(query)
            .map_err(RetainedFactsError::Sqlite)
    };
    let mut statement = prepare(&sql(&visible))?;
    let mut rows = statement
        .query(params)
        .map_err(RetainedFactsError::UnreadableLedger)?;
    let mut terminals = Vec::new();
    while let Some(row) = rows.next().map_err(RetainedFactsError::Sqlite)? {
        let Some(seq) = row
            .get::<_, Option<i64>>(0)
            .map_err(RetainedFactsError::Sqlite)?
        else {
            drop(rows);
            statement = prepare(&exact_sql(&visible))?;
            rows = statement
                .query(params)
                .map_err(RetainedFactsError::UnreadableLedger)?;
            continue;
        };
        let data =
            grapt_store::stored_terminal::classify(row, 1).map_err(RetainedFactsError::Sqlite)?;
        let seq = u64::try_from(seq).map_err(RetainedFactsError::NegativeTerminalSequence)?;
        let StoredTerminal::Readable(fact) = data else {
            continue;
        };
        terminals.push((seq, fact));
    }
    Ok(TerminalWindow {
        rows: terminals,
        visibility,
        cut,
    })
}
