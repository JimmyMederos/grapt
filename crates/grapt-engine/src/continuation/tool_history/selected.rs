//! One bounded probe for the calls of a retained terminal window.
//! Decode each target's metadata and read its artifacts only when consumed:
//! a later corrupt call must not mask an earlier refusal or change a prefix.
use super::{
    assemble_content, decode_permission_calls, decode_tool_identities, merge_identities,
    CallContent, ToolWindow,
};
use crate::continuation::rows::{StoredCall, WindowError, MAX_CONTINUATION_ROWS};
use grapt_provider::ToolName;
use grapt_session::HistoryReadError;
use grapt_store::event::session_message::{decode_appended, ContentAppendedFact};
use grapt_store::history_visibility::HistoryVisibility;
use grapt_types::{ContentKind, EventId, ToolCallId};
use rusqlite::Row;

#[cfg(test)]
thread_local! {
    pub(in crate::continuation) static BATCH_QUERIES: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

const SHARED_DATA_BYTES: usize = 512 * 1024;

// Exact tool_call_page_for spans the full visible history, even beyond the
// cut. Only asks and identities use the exclusive upper bound. A NULL key
// belongs to every target, as in the individual readers.
pub(in crate::continuation) fn sql(visible: &str) -> String {
    format!(
        "SELECT e.type, e.seq, e.data, e.id, e.created,
            CASE WHEN NOT json_valid(e.data) THEN NULL
              WHEN e.type = 'session.content.appended.1' THEN
                CASE WHEN json_extract(e.data, '$.item.kind') = 'tool'
                       AND json_type(e.data, '$.item.call') = 'text'
                     THEN json_extract(e.data, '$.item.call') END
              WHEN e.type = 'permission.asked.2' THEN
                CASE WHEN json_type(e.data, '$.source.callID') = 'text'
                     THEN json_extract(e.data, '$.source.callID') END
              WHEN json_type(e.data, '$.callID') = 'text'
                THEN json_extract(e.data, '$.callID') END AS named
         FROM event e WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1
           AND e.type IN ('session.content.appended.1', 'permission.asked.2',
                          'session.tool.input.started.1', 'session.tool.input.started.2')
           AND {visible}
           AND CASE WHEN e.type != 'session.content.appended.1' THEN e.seq < ?2
                    WHEN NOT json_valid(e.data) THEN 1
                    ELSE json_extract(e.data, '$.item.kind') IS NULL OR
                         json_extract(e.data, '$.item.kind') NOT IN ('text','reasoning','opaque') END
           AND (named IS NULL OR named IN (SELECT value FROM json_each(?3)))
         ORDER BY e.type, e.seq LIMIT ?4"
    )
}

#[derive(Default)]
struct Pages {
    content: Vec<(u64, ToolCallId, ContentAppendedFact)>,
    permissions: Metadata,
    local: Metadata,
    hosted: Metadata,
}

#[derive(Default)]
struct Metadata(Vec<(u64, Option<String>, String)>);

impl Metadata {
    fn for_call(&self, call: &ToolCallId) -> Vec<(u64, String)> {
        self.0
            .iter()
            .filter(|(_, key, _)| key.as_ref().is_none_or(|key| key == call.as_str()))
            .map(|(seq, _, data)| (*seq, data.clone()))
            .collect()
    }
}

impl Pages {
    // If any stored column or content envelope is ambiguous, let the strict
    // page reader diagnose it at its original place in the target order.
    fn push(&mut self, row: &Row<'_>, bytes: &mut usize) -> Option<()> {
        let kind = row.get_ref(0).ok()?.as_str().ok()?;
        let seq = u64::try_from(row.get::<_, i64>(1).ok()?).ok()?;
        let data = row.get_ref(2).ok()?.as_str().ok()?;
        *bytes = bytes.checked_add(data.len())?;
        if *bytes > SHARED_DATA_BYTES {
            return None;
        }
        let key = row.get_ref(5).ok()?.as_str_or_null().ok()?;
        let metadata = match kind {
            "permission.asked.2" => &mut self.permissions,
            "session.tool.input.started.1" => &mut self.local,
            "session.tool.input.started.2" => &mut self.hosted,
            "session.content.appended.1" => {
                row.get_ref(3)
                    .ok()?
                    .as_str()
                    .ok()?
                    .parse::<EventId>()
                    .ok()?;
                row.get::<_, i64>(4).ok()?;
                let fact = decode_appended(&serde_json::from_str(data).ok()?).ok()?;
                let ContentKind::Tool { call } = fact.item().kind() else {
                    return None;
                };
                // SQLite and serde can disagree on a duplicate JSON field.
                if call.as_str() != key? {
                    return None;
                }
                self.content.push((seq, call.clone(), fact));
                return Some(());
            }
            _ => return None,
        };
        metadata
            .0
            .push((seq, key.map(str::to_owned), data.to_owned()));
        Some(())
    }
}

pub(in crate::continuation) struct SelectedCalls<'a> {
    reader: &'a ToolWindow<'a>,
    pages: Option<Pages>,
}

impl ToolWindow<'_> {
    pub(in crate::continuation) fn select<'a>(
        &'a self,
        targets: &[ToolCallId],
        visibility: &HistoryVisibility,
    ) -> Result<SelectedCalls<'a>, WindowError> {
        let pages = self
            .probe(targets, &visibility.sql("e.seq"))
            .map_err(|source| WindowError::History {
                prefix: "tool continuation history is unreadable",
                source: HistoryReadError::Store {
                    session: self.session.as_str().to_owned(),
                    source,
                },
            })?;
        Ok(SelectedCalls {
            reader: self,
            pages,
        })
    }

    fn probe(&self, targets: &[ToolCallId], visible: &str) -> rusqlite::Result<Option<Pages>> {
        // Only the retained-call scope has unbounded content and metadata
        // before a cut. Any other window must use its own exact reader.
        let (None, Some(until), MAX_CONTINUATION_ROWS) =
            (self.window.from, self.window.until, self.window.max_rows)
        else {
            return Ok(None);
        };
        let recorded: Vec<_> = targets
            .iter()
            .map(|call| self.reused.recorded(call))
            .collect();
        let ids: Vec<_> = recorded.iter().map(ToolCallId::as_str).collect();
        let selected = serde_json::to_string(&ids)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let mut statement = self.store.connection().prepare(&sql(visible))?;
        let mut cursor = statement.query((
            self.session.as_str(),
            i64::try_from(until.value())
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
            selected,
            i64::try_from(MAX_CONTINUATION_ROWS + 1)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
        ))?;
        let mut pages = Pages::default();
        let mut bytes = 0;
        let mut count = 0;
        while let Some(row) = cursor.next()? {
            count += 1;
            // One shared ceiling bounds the probe, never a per-call refusal.
            if count > MAX_CONTINUATION_ROWS || pages.push(row, &mut bytes).is_none() {
                return Ok(None);
            }
        }
        #[cfg(test)]
        {
            drop(cursor);
            BATCH_QUERIES
                .set(BATCH_QUERIES.get() + statement.get_status(rusqlite::StatementStatus::Run));
        }
        Ok(Some(pages))
    }
}

impl SelectedCalls<'_> {
    pub(in crate::continuation) fn get(
        &self,
        shown: &ToolCallId,
    ) -> Result<Option<(String, String)>, WindowError> {
        Ok(self.stored(shown)?.map(|call| {
            (
                call.tool
                    .as_ref()
                    .map_or("unknown tool", ToolName::as_str)
                    .to_owned(),
                call.arguments.as_str().to_owned(),
            )
        }))
    }

    fn stored(&self, shown: &ToolCallId) -> Result<Option<StoredCall>, WindowError> {
        let reader = self.reader;
        let Some(pages) = &self.pages else {
            return Ok(reader.calls(Some(shown), None)?.into_iter().next());
        };
        let reused = &reader.reused;
        let target = reused.recorded(shown);
        let permissions =
            decode_permission_calls(reader.host, pages.permissions.for_call(&target), reused)?;
        let identities = merge_identities(
            decode_tool_identities(reader.session, pages.local.for_call(&target), 1, reused)?,
            decode_tool_identities(reader.session, pages.hosted.for_call(&target), 2, reused)?,
            MAX_CONTINUATION_ROWS,
        )?;
        let content = pages
            .content
            .iter()
            .filter(|(_, call, _)| *call == target)
            .map(|(seq, call, fact)| CallContent {
                seq: *seq,
                call,
                message: fact.message(),
                payload: fact.item().payload(),
                disposition: fact.disposition(),
            })
            .collect::<Vec<_>>();
        Ok(assemble_content(
            content.into_iter(),
            &permissions,
            identities,
            reader.artifacts,
            None,
            reused,
        )?
        .into_iter()
        .find(|call| call.call == *shown))
    }
}
