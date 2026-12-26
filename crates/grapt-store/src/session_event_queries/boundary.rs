//! Structural history evidence, without continuation limits or compaction policy.
use super::SessionQueryError;
use crate::write::EventStore;
use grapt_types::{EventSeq, SessionId};

mod probes;
pub use probes::Probe;

fn from_sql(from: Option<EventSeq>) -> Result<i64, SessionQueryError> {
    from.map(|from| i64::try_from(from.value()))
        .transpose()
        .map(|from| from.unwrap_or(i64::MIN))
        .map_err(|source| SessionQueryError::PositionRange {
            detail: "continuation cut exceeds SQLite range",
            source,
        })
}

fn decoded(seq: Option<i64>, detail: &'static str) -> Result<Option<EventSeq>, SessionQueryError> {
    seq.map(|seq| {
        u64::try_from(seq)
            .map(EventSeq::new)
            .map_err(|source| SessionQueryError::PositionRange { detail, source })
    })
    .transpose()
}

/// Observe the first row past a caller's bound, without materializing payloads.
/// Visibility is deliberately ignored: counting hidden rows is conservative.
pub fn first_over(
    store: &EventStore,
    session: &SessionId,
    from: Option<EventSeq>,
    probe: Probe,
    limit: usize,
) -> Result<Option<EventSeq>, SessionQueryError> {
    let from = from_sql(from)?;
    let limit = i64::try_from(limit).map_err(|source| SessionQueryError::PositionRange {
        detail: "probe bound exceeds SQLite range",
        source,
    })?;
    let seq = store
        .connection()
        .query_row(probe.sql(), (session.as_str(), from, limit), |row| {
            row.get(0)
        })
        .map_err(|source| SessionQueryError::BoundaryProbe {
            probe: probe.label(),
            source,
        })?;
    decoded(seq, "structural boundary has a negative sequence")
}

/// The first exchange start at or after `seq`, a promoted input or an
/// assistant opening: a summary window begins only there, so it holds whole
/// Steps and never starts between a call and its result.
pub fn exchange_start_at_or_after(
    store: &EventStore,
    session: &SessionId,
    seq: EventSeq,
) -> Result<Option<EventSeq>, SessionQueryError> {
    let seq = i64::try_from(seq.value()).map_err(|source| SessionQueryError::PositionRange {
        detail: "window start exceeds SQLite range",
        source,
    })?;
    let found: Option<i64> = store
        .connection()
        .query_row(
            "SELECT MIN(seq) FROM (
               SELECT seq FROM session_message
                WHERE session_id = ?1 AND type IN ('user', 'synthetic') AND seq >= ?2
               UNION ALL
               SELECT seq FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
                AND type IN ('session.assistant-message.opened.1', 'session.assistant-message.opened.2')
                AND seq >= ?2)",
            (session.as_str(), seq),
            |row| row.get(0),
        )
        .map_err(|source| SessionQueryError::SqliteProbe { operation: "window start probe failed", source })?;
    decoded(found, "window start has a negative sequence")
}

pub fn is_promoted(
    store: &EventStore,
    session: &SessionId,
    boundary: EventSeq,
) -> Result<bool, SessionQueryError> {
    let boundary =
        i64::try_from(boundary.value()).map_err(|source| SessionQueryError::PositionRange {
            detail: "promoted boundary exceeds SQLite range",
            source,
        })?;
    store
        .connection()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM session_message
                 WHERE session_id = ?1 AND type IN ('user', 'synthetic') AND seq = ?2)",
            (session.as_str(), boundary),
            |row| row.get(0),
        )
        .map_err(|source| SessionQueryError::SqliteProbe {
            operation: "promoted boundary check failed",
            source,
        })
}

pub fn is_assistant_opening(
    store: &EventStore,
    session: &SessionId,
    boundary: EventSeq,
) -> Result<bool, SessionQueryError> {
    let boundary =
        i64::try_from(boundary.value()).map_err(|source| SessionQueryError::PositionRange {
            detail: "assistant boundary exceeds SQLite range",
            source,
        })?;
    let visible =
        crate::history_visibility::HistoryVisibility::read(store.connection(), session)?.sql("seq");
    store
        .connection()
        .query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM event
                     WHERE aggregate_family = 'session' AND aggregate_id = ?1
                       AND {visible}
                       AND type IN ('session.assistant-message.opened.1',
                                    'session.assistant-message.opened.2')
                       AND seq = ?2)"
            ),
            (session.as_str(), boundary),
            |row| row.get(0),
        )
        .map_err(|source| SessionQueryError::SqliteProbe {
            operation: "assistant boundary check failed",
            source,
        })
}

pub fn latest_assistant_opening(
    store: &EventStore,
    session: &SessionId,
    from: Option<EventSeq>,
    before: Option<EventSeq>,
) -> Result<Option<EventSeq>, SessionQueryError> {
    let from = from_sql(from)?;
    let before = before
        .map(|before| i64::try_from(before.value()))
        .transpose()
        .map_err(|source| SessionQueryError::PositionRange {
            detail: "continuation window exceeds SQLite range",
            source,
        })?
        .unwrap_or(i64::MAX);
    let seq = store
        .connection()
        .query_row(
            "SELECT MAX(seq) FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1
                   AND seq >= ?2 AND seq < ?3
                   AND type IN ('session.assistant-message.opened.1',
                                'session.assistant-message.opened.2')",
            (session.as_str(), from, before),
            |row| row.get(0),
        )
        .map_err(|source| SessionQueryError::SqliteProbe {
            operation: "assistant boundary probe failed",
            source,
        })?;
    decoded(seq, "summary cut has a negative sequence")
}

/// Opening of an exchange whose call is before the cut but output is not.
pub fn split_exchange_opening(
    store: &EventStore,
    session: &SessionId,
    from: Option<EventSeq>,
    until: EventSeq,
) -> Result<Option<EventSeq>, SessionQueryError> {
    let from = from_sql(from)?;
    let until =
        i64::try_from(until.value()).map_err(|source| SessionQueryError::PositionRange {
            detail: "structural boundary exceeds SQLite range",
            source,
        })?;
    let seq = store
        .connection()
        .query_row(
            "SELECT MIN(o.seq) FROM event c
                 JOIN event t ON t.aggregate_family = 'session' AND t.aggregate_id = ?1
                   AND t.type = 'session.tool.terminal.1' AND t.seq >= ?3
                   AND json_valid(t.data)
                   AND json_extract(t.data, '$.call') = json_extract(c.data, '$.item.call')
                 JOIN event o ON o.aggregate_family = 'session' AND o.aggregate_id = ?1
                   AND o.seq <= c.seq
                   AND o.type IN ('session.assistant-message.opened.1',
                                  'session.assistant-message.opened.2')
                   AND json_valid(o.data)
                   AND json_extract(o.data, '$.message') = json_extract(c.data, '$.message')
                 WHERE c.aggregate_family = 'session' AND c.aggregate_id = ?1
                   AND c.seq >= ?2 AND c.seq < ?3
                   AND c.type = 'session.content.appended.1' AND json_valid(c.data)
                   AND json_extract(c.data, '$.item.kind') = 'tool'",
            (session.as_str(), from, until),
            |row| row.get(0),
        )
        .map_err(|source| SessionQueryError::SqliteProbe {
            operation: "split exchange probe failed",
            source,
        })?;
    decoded(seq, "exchange opening has a negative sequence")
}

/// Bounded preview ceiling for local tools whose terminal outputs are
/// projected inline unless excluded by `unpreviewed_tools`.
#[derive(Debug, Clone, Copy)]
pub struct PreviewBudget<'a> {
    pub cap: usize,
    pub unpreviewed_tools: &'a [&'a str],
}

/// Which declared structural ceiling was crossed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclaredBytesKind {
    Text,
    Images,
    ImageCount,
}

/// Separate per-item cap, text, image payload byte, and image count ceilings
/// checked in one SQL scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeclaredBytesLimit {
    pub cap: usize,
    pub text: usize,
    pub images: usize,
    pub image_count: usize,
}

/// First row crossing a declared ceiling and which ceiling it crossed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeclaredBytesOver {
    pub seq: EventSeq,
    pub kind: DeclaredBytesKind,
}

/// First position past a declared-payload budget. No artifact is opened unless
/// text or image-count bounds would overflow with pending local `read` calls.
fn preview_limits(
    cap: usize,
    preview: Option<PreviewBudget<'_>>,
) -> Result<(usize, Option<String>), SessionQueryError> {
    let Some(preview) = preview else {
        return Ok((cap, None));
    };
    let tools = serde_json::to_string(preview.unpreviewed_tools)
        .map_err(SessionQueryError::PreviewEncoding)?;
    Ok((preview.cap, Some(tools)))
}

const DECLARED_BYTES_PREFIX: &str = "WITH local_preview_calls AS (
            SELECT json_extract(data, '$.callID') AS call_id
              FROM event
             WHERE ?5 IS NOT NULL
               AND aggregate_family = 'session'
               AND aggregate_id = ?1
               AND type IN ('session.tool.input.started.1', 'session.tool.input.started.2')
               AND CASE
                     WHEN typeof(data) = 'text' AND json_valid(data)
                     THEN coalesce(json_extract(data, '$.execution'), 'local') = 'local'
                          AND json_type(data, '$.name') = 'text'
                          AND NOT EXISTS (
                              SELECT 1 FROM json_each(?5)
                               WHERE value = json_extract(data, '$.name'))
                     ELSE 0
                   END = 1
        ),
        local_image_calls AS MATERIALIZED (
            SELECT json_extract(data, '$.callID') AS call_id,
                   max(CASE json_extract(data, '$.name')
                         WHEN 'view_image' THEN 1
                         WHEN 'read' THEN 2
                         ELSE 0
                       END) AS image_kind
              FROM event
             WHERE aggregate_family = 'session'
               AND aggregate_id = ?1
               AND type IN ('session.tool.input.started.1', 'session.tool.input.started.2')
               AND CASE
                     WHEN typeof(data) = 'text' AND json_valid(data)
                     THEN json_type(data, '$.callID') = 'text'
                          AND json_extract(data, '$.execution') = 'local'
                          AND json_extract(data, '$.name') IN ('view_image', 'read')
                     ELSE 0
                   END = 1
             GROUP BY call_id
        ),
        nested_calls AS MATERIALIZED (
            SELECT json_extract(data, '$.attempt') AS attempt_id,
                   json_extract(data, '$.call') AS call_id
              FROM event
             WHERE aggregate_family = 'session'
               AND aggregate_id = ?1
               AND type = 'session.tool.nested.started.1'
               AND typeof(data) = 'text'
               AND json_valid(data)
               AND json_type(data, '$.attempt') = 'text'
               AND json_type(data, '$.call') = 'text'
             GROUP BY attempt_id, call_id
        )
        SELECT seq, bytes, terminal, is_previewed, image_bytes, image_count, image_kind FROM (
            SELECT seq, min(max(coalesce(length(CAST(text AS BLOB)), 0), 0), ?4) AS bytes,
                   NULL AS terminal, 0 AS is_previewed,
                   CASE WHEN typeof(metadata_json) = 'text' AND json_valid(metadata_json)
                             AND json_type(metadata_json, '$.userImages.artifacts') = 'array'
                        THEN coalesce((
                            SELECT sum(min(max(coalesce(json_extract(a.value, '$.length'), 0), 0), ?4))
                              FROM json_each(metadata_json, '$.userImages.artifacts') a
                             WHERE a.type = 'object'
                        ), 0)
                        ELSE 0
                   END AS image_bytes,
                   CASE WHEN typeof(metadata_json) = 'text' AND json_valid(metadata_json)
                             AND json_type(metadata_json, '$.userImages.artifacts') = 'array'
                        THEN coalesce((
                            SELECT count(*)
                              FROM json_each(metadata_json, '$.userImages.artifacts') a
                             WHERE a.type = 'object'
                        ), 0)
                        ELSE 0
                   END AS image_count,
                   0 AS image_kind
              FROM session_message
             WHERE session_id = ?1 AND type IN ('user', 'synthetic')
               AND (seq >= ?2 OR seq < 0) AND (?3 IS NULL OR seq < ?3)
            UNION ALL
            SELECT seq, min(max(coalesce(CASE WHEN typeof(data) = 'text' AND json_valid(data)
                THEN json_extract(data, '$.item.payload.length') END, 0), 0), ?4),
                NULL, 0, 0, 0, 0 FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1
               AND (seq >= ?2 OR seq < 0) AND (?3 IS NULL OR seq < ?3)
               AND type = 'session.content.appended.1'
               AND CASE
                     WHEN typeof(data) != 'text' OR json_valid(data) = 0 THEN 1
                     WHEN json_extract(data, '$.item.kind') NOT IN ('reasoning', 'opaque') THEN 1
                     ELSE 0
                   END = 1
            UNION ALL
            SELECT e.seq, 0, ";

const DECLARED_BYTES_SUFFIX: &str = ",
                   CASE WHEN ?5 IS NOT NULL
                         AND typeof(e.data) = 'text'
                         AND json_valid(e.data)
                         AND json_extract(e.data, '$.call') IN (SELECT call_id FROM local_preview_calls)
                        THEN 1 ELSE 0 END AS is_previewed,
                   0 AS image_bytes,
                   0 AS image_count,
                   coalesce(ic.image_kind, 0) AS image_kind
              FROM event e
              LEFT JOIN local_image_calls ic
                ON ic.call_id = CASE
                     WHEN typeof(e.data) = 'text' AND json_valid(e.data)
                     THEN json_extract(e.data, '$.call')
                   END
              LEFT JOIN nested_calls nc
                ON nc.attempt_id = CASE
                     WHEN typeof(e.data) = 'text' AND json_valid(e.data)
                     THEN json_extract(e.data, '$.attempt')
                   END
               AND nc.call_id = CASE
                     WHEN typeof(e.data) = 'text' AND json_valid(e.data)
                     THEN json_extract(e.data, '$.call')
                   END
             WHERE e.aggregate_family = 'session' AND e.aggregate_id = ?1
               AND (e.seq >= ?2 OR e.seq < 0) AND (?3 IS NULL OR e.seq < ?3)
               AND e.type = 'session.tool.terminal.1'
               AND nc.call_id IS NULL)
         ORDER BY seq";

fn declared_bytes_sql(terminal: &str) -> String {
    format!("{DECLARED_BYTES_PREFIX}{terminal}{DECLARED_BYTES_SUFFIX}")
}

#[derive(Default)]
struct DeclaredTotals {
    text: f64,
    images: f64,
    image_count: usize,
    pending_reads: Vec<(usize, usize, grapt_types::ToolTerminalArtifact)>,
    pending_read_image_bytes: f64,
}

impl DeclaredTotals {
    fn drain_pending_reads(
        &mut self,
        is_read_image: Option<&dyn Fn(&grapt_types::ToolTerminalArtifact) -> bool>,
    ) {
        let Some(check) = is_read_image else {
            return;
        };
        if self.pending_reads.is_empty() {
            return;
        }
        self.pending_read_image_bytes = 0f64;
        for (text_charge, image_charge, artifact) in self.pending_reads.drain(..) {
            if check(&artifact) {
                self.text = (self.text - text_charge as f64).max(0f64);
                self.images += image_charge as f64;
                self.image_count = self.image_count.saturating_add(1);
            }
        }
    }

    fn crossed(
        &mut self,
        limits: DeclaredBytesLimit,
        is_read_image: Option<&dyn Fn(&grapt_types::ToolTerminalArtifact) -> bool>,
    ) -> Option<DeclaredBytesKind> {
        let needs_drain = self.text > limits.text as f64
            || (self.images + self.pending_read_image_bytes) > limits.images as f64
            || self.image_count.saturating_add(self.pending_reads.len()) > limits.image_count;
        if needs_drain {
            self.drain_pending_reads(is_read_image);
        }
        if self.text > limits.text as f64 {
            Some(DeclaredBytesKind::Text)
        } else if self.images > limits.images as f64 {
            Some(DeclaredBytesKind::Images)
        } else if self.image_count > limits.image_count {
            Some(DeclaredBytesKind::ImageCount)
        } else {
            None
        }
    }
}

/// The caller owns the per-item charge cap and the separate text, image byte,
/// and image count ceilings. Candidate terminal rows are validated through the
/// shared `crate::event::session_tool_terminal` decoder so only decodable
/// terminals are charged and malformed rows never abort the query. When
/// `is_read_image` is supplied, completed local `read` outputs are checked
/// lazily only if a bound would otherwise be exceeded.
pub fn declared_bytes_over(
    store: &EventStore,
    session: &SessionId,
    from: Option<EventSeq>,
    until: Option<EventSeq>,
    limits: DeclaredBytesLimit,
    preview: Option<PreviewBudget<'_>>,
    is_read_image: Option<&dyn Fn(&grapt_types::ToolTerminalArtifact) -> bool>,
) -> Result<Option<DeclaredBytesOver>, SessionQueryError> {
    let cap = limits.cap;
    // Match the payload reader's saturated range for an out-of-range cut.
    let at = |seq: EventSeq| i64::try_from(seq.value()).unwrap_or(i64::MAX);
    let from = from.map_or(i64::MIN, at);
    let until = until.map(at);
    let cap_sql = i64::try_from(cap).map_err(|source| SessionQueryError::PositionRange {
        detail: "artifact bound",
        source,
    })?;
    let (preview_cap, unpreviewed_json) = preview_limits(cap, preview)?;
    let probe = |source| SessionQueryError::SqliteProbe {
        operation: "declared content boundary probe failed",
        source,
    };
    let sql = declared_bytes_sql(&crate::stored_terminal::bounded_column("e.data"));
    let mut statement = store.connection().prepare(&sql).map_err(probe)?;
    let mut rows = statement
        .query((session.as_str(), from, until, cap_sql, unpreviewed_json))
        .map_err(probe)?;
    let mut totals = DeclaredTotals::default();
    while let Some(row) = rows.next().map_err(probe)? {
        let seq: i64 = row.get(0).map_err(probe)?;
        let terminal = crate::stored_terminal::classify_optional(row, 2).map_err(probe)?;
        match terminal {
            Some(terminal) => {
                let is_previewed: i64 = row.get(3).map_err(probe)?;
                let image_kind: i64 = row.get(6).map_err(probe)?;
                let (bytes, completed_artifact) = terminal_output(terminal);
                if image_kind == 1 && completed_artifact.is_some() {
                    totals.images += bytes.min(cap) as f64;
                    totals.image_count = totals.image_count.saturating_add(1);
                } else {
                    let row_cap = if is_previewed != 0 { preview_cap } else { cap };
                    let text_charge = bytes.min(row_cap);
                    totals.text += text_charge as f64;
                    if image_kind == 2 {
                        if let Some(artifact) = completed_artifact
                            .filter(|artifact| artifact.disposition().is_complete())
                        {
                            let image_charge = bytes.min(cap);
                            totals.pending_read_image_bytes += image_charge as f64;
                            totals
                                .pending_reads
                                .push((text_charge, image_charge, artifact));
                        }
                    }
                }
            }
            None => {
                totals.text += row.get::<_, f64>(1).map_err(probe)?;
                totals.images += row.get::<_, f64>(4).map_err(probe)?;
                let count = row.get::<_, i64>(5).map_err(probe)?;
                if let Ok(count) = usize::try_from(count) {
                    totals.image_count = totals.image_count.saturating_add(count);
                }
            }
        }
        if let Some(kind) = totals.crossed(limits, is_read_image) {
            return decoded(Some(seq), "structural boundary has a negative sequence")
                .map(|seq| seq.map(|seq| DeclaredBytesOver { seq, kind }));
        }
    }
    Ok(None)
}

/// The output a stored terminal declares and its completed artifact if any;
/// an unreadable one declares none.
fn terminal_output(
    terminal: crate::event::session_tool_terminal::StoredTerminal,
) -> (usize, Option<grapt_types::ToolTerminalArtifact>) {
    use crate::event::session_tool_terminal::StoredTerminal;
    use grapt_types::ToolTerminalOutcome;
    let StoredTerminal::Readable(fact) = terminal else {
        return (0, None);
    };
    let (artifact, completed) = match fact.outcome() {
        ToolTerminalOutcome::Completed { output } => (output.as_ref(), true),
        ToolTerminalOutcome::Failed { detail, .. } => (detail.as_ref(), false),
        _ => (None, false),
    };
    let bytes = artifact.map_or(0, |artifact| {
        usize::try_from(artifact.reference().length()).unwrap_or(usize::MAX)
    });
    (bytes, completed.then(|| artifact.cloned()).flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ScratchDir(std::path::PathBuf);
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open_fixture(
    ) -> Result<(EventStore, rusqlite::Connection, SessionId, ScratchDir), Box<dyn std::error::Error>>
    {
        static ORDINAL: AtomicUsize = AtomicUsize::new(0);
        let root = loop {
            let candidate = std::env::temp_dir().join(format!(
                "grapt-boundary-test-{}-{}",
                std::process::id(),
                ORDINAL.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let scratch = ScratchDir(root.clone());
        let database = root.join("events.sqlite3");
        let store =
            EventStore::open(&database, "boundary-test").map_err(|error| error.to_string())?;
        let raw = rusqlite::Connection::open(&database).map_err(|error| error.to_string())?;
        raw.execute_batch(
            "CREATE TABLE session_message (
                id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL,
                text TEXT NOT NULL, delivery TEXT NOT NULL, seq INTEGER NOT NULL,
                description TEXT, metadata_json TEXT
            );",
        )
        .map_err(|error| error.to_string())?;
        let session = "ses_boundary_test"
            .parse::<SessionId>()
            .map_err(|error| error.to_string())?;
        raw.execute(
            "INSERT INTO event_sequence (aggregate_family, aggregate_id, seq) VALUES ('session', ?1, 0)",
            [session.as_str()],
        )
        .map_err(|error| error.to_string())?;
        Ok((store, raw, session, scratch))
    }

    const PREVIEW: Option<PreviewBudget<'static>> = Some(PreviewBudget {
        cap: 32 * 1024,
        unpreviewed_tools: &["read"],
    });

    fn lim(text: usize, images: usize, image_count: usize) -> DeclaredBytesLimit {
        DeclaredBytesLimit {
            cap: 1024 * 1024,
            text,
            images,
            image_count,
        }
    }

    fn check(
        store: &EventStore,
        session: &SessionId,
        limits: DeclaredBytesLimit,
        preview: Option<PreviewBudget<'_>>,
    ) -> Result<Option<DeclaredBytesOver>, SessionQueryError> {
        declared_bytes_over(store, session, None, None, limits, preview, None)
    }

    fn insert_ev(
        raw: &rusqlite::Connection,
        session: &SessionId,
        seq: i64,
        kind: &str,
        data: &str,
    ) -> Result<(), String> {
        raw.execute(
            "INSERT INTO event (id, aggregate_family, aggregate_id, seq, created, type, data, writer_epoch)
             VALUES (?1, 'session', ?2, ?3, 0, ?4, ?5, 1)",
            (format!("ev_{seq}_{kind}"), session.as_str(), seq, kind, data),
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[test]
    fn undecodable_terminal_rows_charge_zero_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let (store, raw, session, _scratch) = open_fixture()?;
        let corrupt_rows = [
            r#"{"outcome":{"output":{"length":1000000}}}"#,
            r#"{"call":"c1","outcome":{"kind":"completed","output":{"length":1000000}}}"#,
            r#"{"attempt":"a1","outcome":{"kind":"completed","output":{"length":1000000}}}"#,
            r#"{"attempt":"a2","call":"c2","outcome":{"output":{"length":1000000}}}"#,
            r#"{"attempt":"a3","call":"c3","outcome":{"kind":"bogus","detail":{"length":1000000}}}"#,
        ];
        for (index, payload) in corrupt_rows.iter().enumerate() {
            let seq = i64::try_from(index + 1).map_err(|_| "seq overflow")?;
            insert_ev(&raw, &session, seq, "session.tool.terminal.1", payload)?;
        }
        assert_eq!(
            check(
                &store,
                &session,
                lim(4 * 1024 * 1024, 16 * 1024 * 1024, 128),
                PREVIEW
            )?,
            None
        );
        assert_eq!(check(&store, &session, lim(0, 0, 0), None)?, None);
        Ok(())
    }

    #[test]
    fn failed_terminals_missing_reason_charge_zero_bytes() -> Result<(), Box<dyn std::error::Error>>
    {
        let (store, raw, session, _scratch) = open_fixture()?;
        for seq in 1i64..=5 {
            let payload = format!(
                r#"{{"attempt":"pat_{seq}","call":"call_{seq}","outcome":{{"kind":"failed","detail":{{"id":"art_{seq}","length":1000000,"digest":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","disposition":"complete"}}}}}}"#
            );
            insert_ev(&raw, &session, seq, "session.tool.terminal.1", &payload)?;
        }
        assert_eq!(
            check(
                &store,
                &session,
                lim(4 * 1024 * 1024, 16 * 1024 * 1024, 128),
                PREVIEW
            )?,
            None
        );
        assert_eq!(check(&store, &session, lim(0, 0, 0), None)?, None);
        Ok(())
    }

    #[test]
    fn malformed_terminal_alongside_valid_nested_start_does_not_abort_query(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (store, raw, session, _scratch) = open_fixture()?;
        insert_ev(
            &raw,
            &session,
            1,
            "session.tool.nested.started.1",
            r#"{"attempt":"pat_nested","call":"call_nested"}"#,
        )?;
        insert_ev(&raw, &session, 2, "session.tool.terminal.1", "{not-json")?;
        assert_eq!(
            check(
                &store,
                &session,
                lim(4 * 1024 * 1024, 16 * 1024 * 1024, 128),
                PREVIEW
            )?,
            None
        );
        Ok(())
    }

    #[test]
    fn invalid_utf8_terminal_text_charges_zero_bytes_without_aborting(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (store, raw, session, _scratch) = open_fixture()?;
        raw.execute(
            "INSERT INTO event (id, aggregate_family, aggregate_id, seq, created, type, data, writer_epoch)
             VALUES ('ev_bad_utf8', 'session', ?1, 1, 0, 'session.tool.terminal.1', CAST(X'7b2261223a22ff227d' AS TEXT), 1)",
            [session.as_str()],
        ).map_err(|error| error.to_string())?;
        let valid: i64 = raw
            .query_row(
                "SELECT json_valid(data) FROM event WHERE id = 'ev_bad_utf8'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(valid, 1);
        assert_eq!(check(&store, &session, lim(0, 0, 0), PREVIEW)?, None);
        Ok(())
    }

    #[test]
    fn fractional_real_content_length_below_budget_does_not_abort(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (store, raw, session, _scratch) = open_fixture()?;
        insert_ev(
            &raw,
            &session,
            1,
            "session.content.appended.1",
            r#"{"item":{"kind":"text","payload":{"length":12.5}}}"#,
        )?;
        assert_eq!(check(&store, &session, lim(100, 100, 128), None)?, None);
        assert_eq!(
            check(&store, &session, lim(12, 100, 128), None)?,
            Some(DeclaredBytesOver {
                seq: EventSeq::new(1),
                kind: DeclaredBytesKind::Text
            })
        );
        Ok(())
    }

    #[test]
    fn legacy_view_image_malformed_user_images_and_hidden_assistant_opening(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (store, raw, session, _scratch) = open_fixture()?;
        raw.execute(
            "INSERT INTO session_message (id, session_id, type, text, delivery, seq, metadata_json)
             VALUES ('msg_bad_arr', ?1, 'user', 'hi', 'promoted', 1, '{\"userImages\":{\"artifacts\":[\"str\",{\"length\":50}]}}')",
            [session.as_str()],
        ).map_err(|e| e.to_string())?;
        insert_ev(
            &raw,
            &session,
            2,
            "session.tool.input.started.1",
            r#"{"callID":"call_v1","name":"view_image"}"#,
        )?;
        insert_ev(
            &raw,
            &session,
            3,
            "session.tool.terminal.1",
            r#"{"attempt":"pat_1","call":"call_v1","outcome":{"kind":"completed","output":{"id":"art_1","length":500,"digest":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","disposition":"complete"}}}"#,
        )?;
        assert_eq!(
            check(&store, &session, lim(100, 10_000, 128), None)?,
            Some(DeclaredBytesOver {
                seq: EventSeq::new(3),
                kind: DeclaredBytesKind::Text
            })
        );
        insert_ev(
            &raw,
            &session,
            1,
            "session.input.promoted.1",
            &serde_json::json!({"sessionID": session.as_str(), "inputID": "msg_bad_arr"})
                .to_string(),
        )?;
        insert_ev(
            &raw,
            &session,
            4,
            "session.assistant-message.opened.2",
            "{}",
        )?;
        assert!(is_assistant_opening(&store, &session, EventSeq::new(4))?);
        insert_ev(
            &raw,
            &session,
            5,
            "session.revert.committed.1",
            &serde_json::json!({"sessionID": session.as_str(), "to": "msg_bad_arr"}).to_string(),
        )?;
        assert!(!is_assistant_opening(&store, &session, EventSeq::new(4))?);
        Ok(())
    }

    fn assert_uncorrelated_plan(
        store: &EventStore,
        session: &SessionId,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let sql = declared_bytes_sql(&crate::stored_terminal::bounded_column("e.data"));
        let mut stmt = store
            .connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let plan_lines: Vec<String> = stmt
            .query_map(
                (
                    session.as_str(),
                    i64::MIN,
                    Option::<i64>::None,
                    1_048_576i64,
                    Some(r#"["read"]"#),
                ),
                |r| r.get::<_, String>(3),
            )?
            .collect::<Result<_, _>>()?;
        let plan_text = plan_lines.join("\n");
        assert!(
            plan_text.contains("MATERIALIZE local_image_calls")
                && plan_text.contains("SEARCH ic USING AUTOMATIC COVERING INDEX"),
            "{plan_text}"
        );
        for (idx, line) in plan_lines.iter().enumerate() {
            if line.contains("CORRELATED") {
                assert!(
                    plan_lines
                        .get(idx + 1)
                        .is_some_and(|n| n.contains("VIRTUAL TABLE")),
                    "{plan_text}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn declared_bytes_sql_avoids_correlated_subqueries_and_classifies_tools(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (store, raw, session, _scratch) = open_fixture()?;
        assert_uncorrelated_plan(&store, &session)?;
        let term = |call: &str, id: &str, len: usize| {
            format!(
                r#"{{"attempt":"pat_1","call":"{call}","outcome":{{"kind":"completed","output":{{"id":"{id}","length":{len},"digest":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","disposition":"complete"}}}}}}"#
            )
        };
        for (seq, kind, data) in [
            (
                1i64,
                "session.tool.input.started.2",
                r#"{"callID":"c_view","name":"view_image","execution":"local"}"#.to_owned(),
            ),
            (
                2,
                "session.tool.terminal.1",
                term("c_view", "art_view", 500),
            ),
            (
                3,
                "session.tool.input.started.2",
                r#"{"callID":"c_read","name":"read","execution":"local"}"#.to_owned(),
            ),
            (
                4,
                "session.tool.terminal.1",
                term("c_read", "art_read", 600),
            ),
            (
                5,
                "session.tool.input.started.1",
                r#"{"callID":"c_v1","name":"view_image"}"#.to_owned(),
            ),
            (6, "session.tool.terminal.1", term("c_v1", "art_v1", 200)),
            (
                7,
                "session.tool.input.started.2",
                r#"{"callID":"c_shell","name":"shell","execution":"local"}"#.to_owned(),
            ),
            (
                8,
                "session.tool.terminal.1",
                term("c_shell", "art_shell", 50_000),
            ),
        ] {
            insert_ev(&raw, &session, seq, kind, &data)?;
        }
        let preview = Some(PreviewBudget {
            cap: 100,
            unpreviewed_tools: &["read", "view_image"],
        });
        let read_is_img =
            |art: &grapt_types::ToolTerminalArtifact| art.reference().id().as_str() == "art_read";
        let run = |limits, check_read: bool| {
            declared_bytes_over(
                &store,
                &session,
                None,
                None,
                limits,
                preview,
                check_read
                    .then_some(&read_is_img as &dyn Fn(&grapt_types::ToolTerminalArtifact) -> bool),
            )
        };
        assert_eq!(run(lim(300, 1100, 2), true)?, None);
        assert_eq!(
            run(lim(299, 2000, 10), true)?,
            Some(DeclaredBytesOver {
                seq: EventSeq::new(8),
                kind: DeclaredBytesKind::Text
            })
        );
        assert_eq!(
            run(lim(500, 2000, 10), false)?,
            Some(DeclaredBytesOver {
                seq: EventSeq::new(4),
                kind: DeclaredBytesKind::Text
            })
        );
        assert_eq!(
            run(lim(500, 1099, 10), true)?,
            Some(DeclaredBytesOver {
                seq: EventSeq::new(4),
                kind: DeclaredBytesKind::Images
            })
        );
        Ok(())
    }
}
