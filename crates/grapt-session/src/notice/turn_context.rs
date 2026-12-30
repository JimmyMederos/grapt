//! Private request annotations. The existing notice envelope lets older
//! readers skip these rows without a migration or a new event version.
use super::{conversation_rows, query, NoticeError, MAX_NOTICE_DATA_BYTES};
use grapt_store::EventStore;
use grapt_types::{DeterministicAuthorities, EventSeq, SessionId};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(super) const KIND: &str = "turn-context";

/// Only the placement of external continuity survives. Its bytes must come
/// from an authorized resume on *this* request, including after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Continuity([u8; 32]);

impl Continuity {
    pub fn of(content: &str) -> Self {
        Self(Sha256::digest(content).into())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TurnDelta {
    pub notices: Vec<String>,
    /// Complete standing state after a change, distinct from the messages emitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice_state: Option<Vec<String>>,
    pub session_start: Option<String>,
    pub prompt_submit: Option<String>,
    pub continuity: Option<Continuity>,
}

impl TurnDelta {
    pub fn is_empty(&self) -> bool {
        self.notices.is_empty()
            && self.session_start.is_none()
            && self.prompt_submit.is_none()
            && self.continuity.is_none()
    }
}

#[derive(Serialize, Deserialize)]
struct Data {
    kind: String,
    session: String,
    prompt: u64,
    delta: TurnDelta,
}

pub fn record(
    store: &mut EventStore,
    authorities: &DeterministicAuthorities<'_>,
    session: &SessionId,
    prompt: EventSeq,
    delta: TurnDelta,
) -> Result<(), NoticeError> {
    if !delta.is_empty() {
        let data = serde_json::to_value(Data {
            kind: KIND.to_owned(),
            session: session.to_string(),
            prompt: prompt.value(),
            delta,
        })?;
        query::record_data_notice(store, authorities, session, &data)?;
    }
    Ok(())
}

/// Reserve space for two hooks, the warning messages and their complete
/// standing state, including JSON escaping and the enclosing notice.
pub fn bounded(text: &str, budget: usize) -> String {
    let mut left = budget;
    for (index, ch) in text.char_indices() {
        let cost = match ch {
            '"' | '\\' => 2,
            c if c.is_control() => 6,
            c => c.len_utf8(),
        };
        let Some(remaining) = left.checked_sub(cost) else {
            return format!("{} [context truncated]", &text[..index]);
        };
        left = remaining;
    }
    text.to_owned()
}

pub(crate) fn predicate() -> String {
    format!("type = 'session.notice.recorded.1' AND CASE WHEN length(CAST(data AS BLOB)) <= {MAX_NOTICE_DATA_BYTES}
        AND json_valid(data) THEN json_extract(data, '$.kind') = '{KIND}' ELSE 0 END")
}

/// Only the active window may supply new placements. Preserved prompts
/// replay the rows committed before the compaction that first kept them.
#[derive(Debug, Clone, Copy)]
pub enum Window {
    Active(u64),
    Preserved(u64),
}

impl Window {
    fn filter(self, visible: &str) -> String {
        // HistoryVisibility already excludes undone prompts and annotations.
        let rewrite = format!("FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
            AND {visible} AND (type LIKE 'session.compaction.ended.%' OR type LIKE 'session.moved.%')");
        match self {
            Self::Active(_) => {
                format!("seq < ?2 AND seq > COALESCE((SELECT MAX(seq) {rewrite} AND seq < ?2), -1)")
            }
            Self::Preserved(_) => format!(
                "seq < (SELECT MIN(seq) {rewrite} AND seq >= ?2)
                AND seq > COALESCE((SELECT MAX(seq) {rewrite} AND seq < ?2), -1)"
            ),
        }
    }
}

/// Stream one bounded row at a time. Limit rows independently of rendered
/// items because expired continuity can legitimately project to nothing.
pub fn visit<E: From<NoticeError>>(
    connection: &Connection,
    session: &SessionId,
    window: Window,
    mut accept: impl FnMut(EventSeq, TurnDelta) -> Result<(), E>,
) -> Result<(), E> {
    const MAX_ROWS: usize = 4 * crate::MAX_TOOL_CALL_PAGE_ROWS;
    let visible = conversation_rows(connection, session)?;
    let filter = window.filter(&visible);
    let (Window::Active(bound) | Window::Preserved(bound)) = window;
    let mut query =
        connection
            .prepare(&format!(
            "SELECT seq, data FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
              AND {visible} AND {filter} AND {} ORDER BY seq LIMIT {}", predicate(), MAX_ROWS + 1
        ))
            .map_err(NoticeError::from)?;
    let mut rows = query
        .query((session.as_str(), i64::try_from(bound).unwrap_or(i64::MAX)))
        .map_err(NoticeError::from)?;
    let mut count = 0;
    let mut bytes = 0usize;
    while let Some(row) = rows.next().map_err(NoticeError::from)? {
        count += 1;
        let raw: String = row.get(1).map_err(NoticeError::from)?;
        bytes = bytes.saturating_add(raw.len());
        if count > MAX_ROWS || bytes > 32 * 1024 * 1024 {
            return Err(NoticeError::Bound("turn context exceeds its read bound").into());
        }
        let seq = u64::try_from(row.get::<_, i64>(0).map_err(NoticeError::from)?)
            .map_err(NoticeError::from)?;
        let data: Data = serde_json::from_str(&raw).map_err(NoticeError::from)?;
        if data.session != session.as_str() || data.prompt >= seq || data.delta.is_empty() {
            return Err(NoticeError::Invalid("invalid turn context anchor").into());
        }
        if data.prompt < bound {
            accept(EventSeq::new(data.prompt), data.delta)?;
        }
    }
    Ok(())
}

/// Re-encode only known, non-authority fields against the copied promotion.
/// Windowed forks may omit the referenced promotion entirely.
pub(crate) fn remap(
    raw: &mut serde_json::Value,
    parent: &SessionId,
    child: &SessionId,
    prompts: &std::collections::HashMap<i64, u64>,
) -> Result<bool, NoticeError> {
    let mut data: Data = serde_json::from_value(raw.take())?;
    if data.session != parent.as_str() || data.kind != KIND {
        return Err(NoticeError::Invalid("foreign turn context anchor"));
    }
    let Some(prompt) = prompts.get(&i64::try_from(data.prompt)?) else {
        return Ok(false);
    };
    data.prompt = *prompt;
    data.session = child.to_string();
    data.delta.continuity = None;
    if data.delta.is_empty() {
        return Ok(false);
    }
    *raw = serde_json::to_value(data)?;
    if raw.to_string().len() > MAX_NOTICE_DATA_BYTES {
        return Err(NoticeError::Bound(
            "forked turn context exceeds its byte bound",
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_and_oversized_notices_are_skipped_before_extraction() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        let query = format!(
            "SELECT {} FROM (SELECT 'session.notice.recorded.1' AS type, ?1 AS data)",
            predicate()
        );
        let valid = r#"{"kind":"turn-context"}"#;
        for (raw, expected) in [
            ("{".to_owned(), false),
            (
                format!("{valid}{}", " ".repeat(MAX_NOTICE_DATA_BYTES)),
                false,
            ),
            (valid.to_owned(), true),
        ] {
            assert_eq!(
                db.query_row(&query, [raw], |row| row.get::<_, bool>(0))?,
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn escaped_hooks_and_many_broken_skills_fit_one_notice() -> Result<(), serde_json::Error> {
        let huge = "警告\u{0}\\\"".repeat(100_000);
        let notices = vec![bounded(&huge, 6 * 1024); 4];
        assert!(notices[0].ends_with("[context truncated]"));
        let data = Data {
            kind: KIND.to_owned(),
            session: "s".repeat(256),
            prompt: u64::MAX,
            delta: TurnDelta {
                notice_state: Some(notices.clone()),
                notices,
                session_start: Some(bounded(&huge, 30 * 1024)),
                prompt_submit: Some(bounded(&huge, 30 * 1024)),
                continuity: Some(Continuity::of("live")),
            },
        };
        assert!(serde_json::to_vec(&data)?.len() < MAX_NOTICE_DATA_BYTES);
        Ok(())
    }
}
