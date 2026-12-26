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

// Invalid terminals still consume a LIMIT slot. Exclude only exact, non-NULL
// nested pairs, including nested starts outside the visible terminal window.
pub(super) fn sql(visible: &str) -> String {
    let data = grapt_store::stored_terminal::bounded_column("e.data");
    format!(
        "SELECT e.seq, {data} FROM event e
         WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1
           AND e.type = 'session.tool.terminal.1' AND e.seq > ?4 AND e.seq < ?2
           AND {visible}
           AND CASE WHEN NOT json_valid(e.data) THEN 1
               WHEN json_extract(e.data, '$.attempt') IS NULL OR json_extract(e.data, '$.call') IS NULL THEN 1
               ELSE (json_extract(e.data, '$.attempt'), json_extract(e.data, '$.call')) NOT IN (
                   SELECT json_extract(n.data, '$.attempt'), json_extract(n.data, '$.call')
                   FROM event n WHERE n.aggregate_family = 'session' AND n.aggregate_id = ?1
                   AND n.type = 'session.tool.nested.started.1' AND json_valid(n.data)
                   AND json_extract(n.data, '$.attempt') IS NOT NULL AND json_extract(n.data, '$.call') IS NOT NULL) END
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
    let mut statement = store
        .connection()
        .prepare(&sql(&visibility.sql("e.seq")))
        .map_err(RetainedFactsError::Sqlite)?;
    let rows = statement
        .query_map((session.as_str(), until, limit, after), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                grapt_store::stored_terminal::classify(row, 1)?,
            ))
        })
        .map_err(RetainedFactsError::UnreadableLedger)?;
    let mut terminals = Vec::new();
    for row in rows {
        let (seq, data) = row.map_err(RetainedFactsError::Sqlite)?;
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
