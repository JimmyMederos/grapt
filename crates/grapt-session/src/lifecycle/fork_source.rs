// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: resolve the parent spawn-call cutoff through the
// existing Session owner; see THIRD_PARTY_NOTICES.md.
//! Resolve a closed conversation prefix from the canonical tool manifest.

use super::{
    CopiedRow, SessionLifecycleError, MAX_FORK_DATA_BYTES, MAX_FORK_ROWS, MAX_FORK_ROW_BYTES,
};
use crate::history::{HistoryRow, MessageHistory};
use grapt_store::event::{session_message, session_tool_identity};
use grapt_store::EventStore;
use grapt_types::{EventSeq, SessionId, ToolCallId};
use rusqlite::OptionalExtension as _;
use serde_json::Value;
use std::collections::HashSet;
use std::num::NonZeroUsize;

/// How much of the parent's conversation a spawned child inherits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkTurns {
    All,
    /// Only the most recent turns, the spawning one included. A turn opens at
    /// a user prompt; one that steers a running turn belongs to it.
    Last(NonZeroUsize),
}

/// The promotion that opens the window of `turns` ending at `through`, or
/// `None` when the parent holds fewer turns.
pub(super) fn window_start(
    store: &EventStore,
    parent: &SessionId,
    through: i64,
    turns: ForkTurns,
) -> Result<Option<i64>, SessionLifecycleError> {
    let turns = match turns {
        // Every turn takes a row, so no fork can carry this many.
        ForkTurns::Last(turns) if turns.get() < MAX_FORK_ROWS => turns.get(),
        ForkTurns::Last(_) | ForkTurns::All => return Ok(None),
    };
    let conn = store.connection();
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(conn, parent)?.sql("seq");
    // An input too large or malformed to read is no boundary, so the window
    // reaches past it and the copy refuses the row by its real cause.
    let readable =
        format!("length(CAST(data AS BLOB)) <= {MAX_FORK_ROW_BYTES} AND json_valid(data)");
    let mut query = conn.prepare(&format!(
        "WITH prompt(id, queued) AS MATERIALIZED (
           SELECT json_extract(data, '$.inputID'), json_extract(data, '$.input.delivery') = 'queue'
           FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND type = 'session.input.admitted.1'
             AND CASE WHEN {readable} THEN json_extract(data, '$.input.type') END = 'user')
         SELECT seq, COALESCE(prompt.queued, 0) FROM event JOIN prompt
           ON prompt.id = CASE WHEN {readable} THEN json_extract(data, '$.inputID') END
         WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND seq <= ?2 AND {visible}
           AND type = 'session.input.promoted.1'
         ORDER BY seq DESC LIMIT {MAX_FORK_ROWS}"
    ))?;
    let prompts = query
        .query_map(rusqlite::params![parent.as_str(), through], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<Vec<(i64, bool)>, _>>()?;
    let first_start: Option<i64> = conn.query_row(
        "SELECT MIN(seq) FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND type = 'session.execution.started.1'",
        [parent.as_str()],
        |row| row.get(0),
    )?;
    let mut opened = 0;
    let mut newer = i64::MAX;
    for (index, &(seq, queued)) in prompts.iter().enumerate() {
        let opens = if queued {
            // The inbox promotes a queued prompt only once the turn before it
            // is over, though one execution may run several of them.
            true
        } else if first_start.is_some_and(|start| start < newer) {
            // This session ran the prompt itself, and rewind's rule tells a
            // steer from a prompt that found the session idle.
            match crate::rewind::verify_not_mid_execution(conn, parent, seq) {
                Err(crate::rewind::RewindError::MidExecution) => false,
                checked => checked.map(|()| true)?,
            }
        } else {
            let older = prompts.get(index + 1).map(|(seq, _)| *seq);
            follows_an_answer(conn, parent, &visible, older, seq)?
        };
        opened += usize::from(opens);
        if opened == turns {
            return Ok(Some(seq));
        }
        newer = seq;
    }
    Ok(None)
}

/// Whether an unqueued prompt a fork inherited opens a turn. A fork copies no
/// execution rows, so the Steps since the `older` prompt decide: a finished or
/// failed answer ended that turn, while one that called tools, was cut off or
/// never came was still running when this prompt steered it.
fn follows_an_answer(
    conn: &rusqlite::Connection,
    parent: &SessionId,
    visible: &str,
    older: Option<i64>,
    seq: i64,
) -> Result<bool, SessionLifecycleError> {
    let Some(older) = older else {
        return Ok(true);
    };
    let ended = conn
        .query_row(
            &format!(
                "SELECT type LIKE 'session.step.failed.%' OR CASE WHEN json_valid(data)
                   THEN json_extract(data, '$.completion') END IS 'asserted-complete'
                 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
                   AND seq > ?2 AND seq < ?3 AND {visible}
                   AND type IN ('session.step.ended.2', 'session.step.ended.3',
                                'session.step.failed.2', 'session.step.failed.3')
                 ORDER BY seq DESC LIMIT 1"
            ),
            rusqlite::params![parent.as_str(), older, seq],
            |row| row.get(0),
        )
        .optional()?;
    Ok(ended.unwrap_or(false))
}

/// Refuse a window holding a promotion whose admission the copy could not
/// match: the admission may stand before the window, where one that is too
/// large or malformed names no input, and skipping it would lose the prompt.
pub(super) fn require_admissions(rows: &[CopiedRow]) -> Result<(), SessionLifecycleError> {
    let input = |row: &CopiedRow| row.data.get("inputID")?.as_str().map(str::to_owned);
    let admitted: HashSet<_> = rows
        .iter()
        .filter(|row| row.kind == "session.input.admitted")
        .filter_map(input)
        .collect();
    let lost = rows
        .iter()
        .filter(|row| row.kind == "session.input.promoted")
        .any(|row| input(row).is_none_or(|input| !admitted.contains(&input)));
    if lost {
        return Err(corrupt(
            "an inherited input's admission is absent, malformed or over its read bound",
        ));
    }
    Ok(())
}

/// Drop facts a window holds about work that began before `start`, such as the
/// outcome recovery records for a call a stopped process lost. The child has no
/// such message, call or Step, so the fact would answer nothing it can see.
pub(super) fn drop_earlier_work(
    store: &EventStore,
    parent: &SessionId,
    start: i64,
    rows: Vec<CopiedRow>,
) -> Result<Vec<CopiedRow>, SessionLifecycleError> {
    let mut earlier = store.connection().prepare(
        "SELECT EXISTS(SELECT 1 FROM event
         WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND seq < ?2
           AND type IN ('session.assistant-message.opened.1', 'session.assistant-message.opened.2',
                        'session.content-block.opened.1')
           AND CASE WHEN length(CAST(data AS BLOB)) <= 16384 AND json_valid(data)
             THEN CAST(json_extract(data, '$.' || ?3) AS TEXT) END = ?4)",
    )?;
    let mut begun: HashSet<(&str, String)> = HashSet::new();
    let mut kept = Vec::with_capacity(rows.len());
    for row in rows {
        let named = |at| match row.data.pointer(at)? {
            Value::String(id) => Some(id.clone()),
            Value::Number(step) => Some(step.to_string()),
            _ => None,
        };
        // A row that names nothing readable is kept for its reader to report.
        let holds = |what, at| named(at).is_none_or(|id| begun.contains(&(what, id)));
        // A Step may fail, or an attempt be charged, before any message opens:
        // only one that opened before the window is earlier work.
        let mut began_here = |what, at| match named(at) {
            Some(id) if !begun.contains(&(what, id.clone())) => earlier
                .query_row(rusqlite::params![parent.as_str(), start, what, id], |row| {
                    row.get::<_, bool>(0)
                })
                .map(|earlier| !earlier),
            _ => Ok(true),
        };
        let (keep, begins): (bool, &[(&str, &str)]) = match row.kind.as_str() {
            "session.assistant-message.opened" => (
                true,
                &[
                    ("message", "/message"),
                    ("attempt", "/attempt"),
                    ("step", "/step"),
                ],
            ),
            "session.content-block.opened" => {
                (holds("message", "/message"), &[("attempt", "/attempt")])
            }
            // An older call has no manifest, only its place in the message.
            "session.content.appended" => (holds("message", "/message"), &[("call", "/item/call")]),
            "session.tool.input.started" | "session.tool.call.projected" => (
                holds("message", "/assistantMessageID"),
                &[("call", "/callID")],
            ),
            "session.tool.nested.started" => (holds("call", "/parent"), &[("call", "/call")]),
            "session.tool.terminal" => (holds("call", "/call"), &[]),
            "session.step.ended" | "session.step.failed" => (began_here("step", "/step")?, &[]),
            "session.usage.observed" => (began_here("attempt", "/attempt")?, &[]),
            _ => (true, &[]),
        };
        if keep {
            begun.extend(
                begins
                    .iter()
                    .filter_map(|(what, at)| Some((*what, named(at)?))),
            );
            kept.push(row);
        }
    }
    Ok(kept)
}

/// `SessionStore::record` folds these lifecycle kinds before the fork copies
/// conversation. Bound that prerequisite read as well as the copy itself.
pub(super) fn check_record(
    store: &EventStore,
    parent: &SessionId,
) -> Result<(), SessionLifecycleError> {
    let (rows, bytes, largest): (i64, i64, i64) = store.connection().query_row(
        "SELECT COUNT(*), COALESCE(SUM(length(CAST(data AS BLOB))),0),
                COALESCE(MAX(length(CAST(data AS BLOB))),0)
         FROM event WHERE aggregate_family='session' AND aggregate_id=?1
           AND type IN ('session.created.1','session.renamed.1',
                        'session.agent.selected.1','session.model.selected.1',
                        'session.preset.selected.1','session.launched.1',
                        'session.prompt-cache.pinned.1')",
        [parent.as_str()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if u64::try_from(rows).map_or(true, |rows| rows > MAX_FORK_ROWS as u64) {
        return Err(SessionLifecycleError::ForkTooLong);
    }
    if u64::try_from(bytes).map_or(true, |bytes| bytes > MAX_FORK_DATA_BYTES as u64)
        || u64::try_from(largest).map_or(true, |bytes| bytes > MAX_FORK_ROW_BYTES as u64)
    {
        return Err(SessionLifecycleError::ForkDataTooLong);
    }
    Ok(())
}

pub(super) fn before_call(
    store: &EventStore,
    parent: &SessionId,
    call: &ToolCallId,
) -> Result<i64, SessionLifecycleError> {
    if call.as_str().len() > 512 {
        return Err(corrupt("tool call identity exceeds its bound"));
    }
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(store.connection(), parent)?
            .sql("seq");
    let (manifest_seq, version, data) = exact(
        store,
        parent,
        "session.tool.input.started",
        "callID",
        call.as_str(),
        &visible,
    )?;
    let identity = session_tool_identity::decode(version, &data)
        .map_err(|error| corrupt(error.to_string()))?;
    if identity.session != *parent || identity.call != *call {
        return Err(corrupt("tool manifest belongs to a different source"));
    }
    let (opened_seq, version, data) = exact(
        store,
        parent,
        "session.assistant-message.opened",
        "message",
        identity.message.as_str(),
        &visible,
    )?;
    let opened = match version {
        1 => session_message::decode_opened(&data),
        2 => session_message::decode_opened_v2(&data),
        _ => return Err(corrupt("unsupported assistant opening version")),
    }
    .map_err(|error| corrupt(error.to_string()))?;
    if opened.message() != &identity.message || opened_seq <= 0 || opened_seq >= manifest_seq {
        return Err(corrupt("tool manifest has no preceding assistant opening"));
    }
    Ok(opened_seq - 1)
}

fn exact(
    store: &EventStore,
    parent: &SessionId,
    kind: &str,
    field: &str,
    identity: &str,
    visible: &str,
) -> Result<(i64, u32, Value), SessionLifecycleError> {
    let mut query = store.connection().prepare(&format!(
        "SELECT seq, CASE WHEN length(CAST(type AS BLOB)) <= 256 THEN type END,
                CASE WHEN length(CAST(data AS BLOB)) <= 16384 THEN data END
         FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND rtrim(type, '0123456789') = ?2 || '.' AND {visible}
           AND CASE WHEN json_valid(data) THEN json_extract(data, ?3) = ?4 ELSE 1 END
         ORDER BY seq LIMIT 2"
    ))?;
    let mut rows = query.query(rusqlite::params![
        parent.as_str(),
        kind,
        format!("$.{field}"),
        identity
    ])?;
    let row = rows
        .next()?
        .ok_or_else(|| corrupt("fork source is absent"))?;
    let seq: i64 = row.get(0)?;
    let versioned: Option<String> = row.get(1)?;
    let versioned = versioned.ok_or_else(|| corrupt("fork source type exceeds its read bound"))?;
    let raw: Option<String> = row.get(2)?;
    let raw = raw.ok_or(SessionLifecycleError::ForkDataTooLong)?;
    let version = versioned
        .rsplit_once('.')
        .and_then(|(_, version)| version.parse().ok())
        .ok_or_else(|| corrupt("fork source version is invalid"))?;
    let data = serde_json::from_str(&raw).map_err(|error| corrupt(error.to_string()))?;
    if rows.next()?.is_some() {
        return Err(corrupt("fork source identity is repeated"));
    }
    Ok((seq, version, data))
}

fn corrupt(reason: impl Into<String>) -> SessionLifecycleError {
    SessionLifecycleError::Corrupt(reason.into())
}

/// The exact source event must survive rewind in this Session. Resolve before
/// copying so a foreign, hidden or future sequence cannot mint a child.
pub(super) fn cutoff(
    store: &EventStore,
    parent: &SessionId,
    through: EventSeq,
) -> Result<i64, SessionLifecycleError> {
    let seq = i64::try_from(through.value()).map_err(|_| SessionLifecycleError::InvalidCutoff)?;
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(store.connection(), parent)?;
    let exists: bool = store.connection().query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE aggregate_family='session' AND aggregate_id=?1 AND seq=?2)",
        rusqlite::params![parent.as_str(), seq], |row| row.get(0),
    )?;
    if !exists || !visible.contains(through.value()) {
        return Err(SessionLifecycleError::InvalidCutoff);
    }
    Ok(seq)
}

// Terminal-turn truncation: use canonical visible facts,
// refuse a partial source, and pass the closed prefix to the existing fork owner.
pub(super) fn require_settled(
    parent: &SessionId,
    rows: &[CopiedRow],
) -> Result<(), SessionLifecycleError> {
    use grapt_types::{ContentKind, ToolExecution};
    use std::collections::HashMap;
    let mut history = MessageHistory::default();
    let mut calls = HashMap::new();
    let mut projections = HashSet::new();
    let mut terminals = HashSet::new();
    for row in rows {
        history
            .apply(HistoryRow {
                seq: u64::try_from(row.seq).map_err(|_| corrupt("negative fork sequence"))?,
                kind_name: &row.kind,
                kind_version: row.version.value(),
                data: &row.data,
            })
            .map_err(|error| corrupt(error.to_string()))?;
        match row.kind.as_str() {
            "session.tool.input.started" => {
                let identity = session_tool_identity::decode(row.version.value(), &row.data)
                    .map_err(|error| corrupt(error.to_string()))?;
                if identity.session != *parent
                    || calls
                        .insert(
                            identity.call,
                            (identity.message, identity.tool, identity.execution),
                        )
                        .is_some()
                {
                    return Err(corrupt("fork tool manifest is foreign or repeated"));
                }
            }
            "session.tool.call.projected" => {
                let projection = grapt_store::event::session_tool_projection::decode(
                    row.version.value(),
                    &row.data,
                )
                .map_err(|error| corrupt(error.to_string()))?;
                let matches_identity =
                    calls
                        .get(&projection.call)
                        .is_some_and(|(message, tool, _)| {
                            *message == projection.message && *tool == projection.canonical
                        });
                if projection.session != *parent
                    || !matches_identity
                    || terminals.contains(&projection.call)
                    || !projections.insert(projection.call)
                {
                    return Err(corrupt(
                        "fork tool projection is foreign, unmatched, mismatched, or repeated",
                    ));
                }
            }
            "session.tool.terminal" => {
                if row.version.value() != 1 {
                    return Err(corrupt("unsupported fork tool terminal"));
                }
                let fact = grapt_store::event::session_tool_terminal::decode(&row.data)
                    .map_err(|error| corrupt(error.to_string()))?;
                if !terminals.insert(fact.call().clone()) {
                    return Err(corrupt("fork tool terminal is repeated"));
                }
            }
            _ => {}
        }
    }
    let messages = history
        .messages()
        .map_err(|error| corrupt(error.to_string()))?;
    if messages.iter().any(|message| message.terminal.is_none())
        || calls.iter().any(|(call, (_, _, execution))| {
            *execution == ToolExecution::Local && !terminals.contains(call)
        })
    {
        return Err(SessionLifecycleError::UnfinishedCutoff);
    }
    for message in messages {
        if let Some(content) = message.content {
            for item in content.items() {
                if let ContentKind::Tool { call } = item.item.kind() {
                    if !calls.contains_key(call) {
                        return Err(corrupt("fork tool call has no identity manifest"));
                    }
                }
            }
        }
    }
    Ok(())
}
