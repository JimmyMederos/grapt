//! The harness-owned warning that replaces quarantine for unknown effects.
//!
//! An unknown outcome admits continuation, so its warning cannot depend on
//! the ordinary projection: a nested child never reaches model history, and
//! retained facts keep only the newest calls. Every request therefore carries
//! one notice for each unknown effect that no tool output already shows. It
//! names the call, never its payload, and is derived from durable history
//! alone, so restart and compaction reproduce it. An unreadable terminal row
//! is no evidence for any call: one that is not JSON gets a notice at its own
//! position, and the call it may have closed is projected without an outcome.
use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_store::event::session_tool_terminal::StoredTerminal;
use grapt_store::write::EventStore;
use grapt_types::{SessionId, ToolTerminalOutcome};
use rusqlite::OptionalExtension as _;

/// Within an epoch, the oldest unknown effects stay frozen in chronological
/// order so later unknown effects never evict or mutate the warm prefix. Past
/// this bound, a single bounded overflow summary notice is emitted at the tail.
/// Across compaction boundaries, the pre-epoch baseline re-selects the newest
/// visible unshown effects before the compaction while opening a fresh in-epoch
/// freeze window, and rewound terminals are excluded via history visibility.
/// Shown rows never count against the bound: an unknown effect whose output a
/// row already carries is warned by that row.
const MAX_NOTICES: usize = 16;

const OVERFLOW_NOTICE: &str = "[Harness notice: Additional unknown effects occurred after the 16 listed above and are not individually listed. They may have partly applied or may still be running. Verify the current state before relying on recent tool calls; do not repeat them blindly.]";

const PRE_EPOCH_OVERFLOW_NOTICE: &str = "[Harness notice: Earlier unknown effects occurred before this epoch and are not individually listed. They may have partly applied or may still be running. Verify the current state before relying on earlier tool calls; do not repeat them blindly.]";

pub(super) fn is_overflow_notice(content: &str) -> bool {
    content == PRE_EPOCH_OVERFLOW_NOTICE
}

/// Identities are stored text of any length. A notice shows at most this many
/// bytes of each, then an ellipsis, so no notice can outgrow the request.
const MAX_SHOWN_IDENTITY_BYTES: usize = 128;

type FoundEffect = (
    u64,
    Option<grapt_types::ToolCallId>,
    Option<grapt_store::event::session_tool_nested::NestedToolStartedFact>,
    bool,
);

/// `(seq, notice)` for each visible unknown terminal before `ceiling` whose
/// own seq is not already a row in `shown`.
pub fn notices(
    store: &EventStore,
    session: &SessionId,
    ceiling: u64,
    shown: &std::collections::BTreeSet<u64>,
) -> Result<Vec<(u64, CodexInputItem)>, UnknownEffectsError> {
    notices_preserving(store, session, ceiling, None, shown)
}

/// Like [`notices`], while keeping `[0..preserved_prefix_until)` on its
/// original oldest-16 ascending freeze window so pre- and post-compaction
/// preserved-prefix wire bytes stay identical even with `> 16` unknown effects.
pub fn notices_preserving(
    store: &EventStore,
    session: &SessionId,
    ceiling: u64,
    preserved_prefix_until: Option<u64>,
    shown: &std::collections::BTreeSet<u64>,
) -> Result<Vec<(u64, CodexInputItem)>, UnknownEffectsError> {
    let ceiling = i64::try_from(ceiling).unwrap_or(i64::MAX);
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(store.connection(), session)?
            .sql("seq");
    let epoch = latest_compaction_before(store, session, &visible, ceiling)?;
    let mut result = Vec::new();
    if let Some(epoch_seq) = epoch {
        let prefix_cut = preserved_prefix_until
            .and_then(|until| i64::try_from(until).ok())
            .filter(|until| *until > 0 && *until < epoch_seq);
        if let Some(prefix_until) = prefix_cut {
            let (prefix_items, prefix_overflow) =
                collect_window(store, session, &visible, (None, prefix_until), true, shown)?;
            result.extend(prefix_items.into_iter().map(format_notice));
            if let Some(seq) = prefix_overflow {
                result.push(notice_item(seq, OVERFLOW_NOTICE.to_owned()));
            }
            let after_prefix = Some(prefix_until - 1);
            let (mut pre, pre_overflow) = collect_window(
                store,
                session,
                &visible,
                (after_prefix, epoch_seq),
                false,
                shown,
            )?;
            pre.reverse();
            if let Some(seq) = pre_overflow {
                result.push(notice_item(seq, PRE_EPOCH_OVERFLOW_NOTICE.to_owned()));
            }
            result.extend(pre.into_iter().map(format_notice));
        } else {
            let (mut pre, pre_overflow) =
                collect_window(store, session, &visible, (None, epoch_seq), false, shown)?;
            pre.reverse();
            if let Some(seq) = pre_overflow {
                result.push(notice_item(seq, PRE_EPOCH_OVERFLOW_NOTICE.to_owned()));
            }
            result.extend(pre.into_iter().map(format_notice));
        }
    }
    let (current, tail_overflow) =
        collect_window(store, session, &visible, (epoch, ceiling), true, shown)?;
    result.extend(current.into_iter().map(format_notice));
    if let Some(seq) = tail_overflow {
        result.push(notice_item(seq, OVERFLOW_NOTICE.to_owned()));
    }
    Ok(result)
}

/// Visible unknown-effect notices strictly below `prefix_until` on the
/// original oldest-16 ascending freeze window, for merging into a preserved
/// leading prefix BEFORE response ordering and join validation.
pub fn notices_in_prefix(
    store: &EventStore,
    session: &SessionId,
    prefix_until: u64,
    shown: &std::collections::BTreeSet<u64>,
) -> Result<Vec<(u64, CodexInputItem)>, UnknownEffectsError> {
    if prefix_until == 0 {
        return Ok(Vec::new());
    }
    let prefix_until = i64::try_from(prefix_until).unwrap_or(i64::MAX);
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(store.connection(), session)?
            .sql("seq");
    let (items, overflow) =
        collect_window(store, session, &visible, (None, prefix_until), true, shown)?;
    let mut result: Vec<(u64, CodexInputItem)> = items.into_iter().map(format_notice).collect();
    if let Some(seq) = overflow {
        result.push(notice_item(seq, OVERFLOW_NOTICE.to_owned()));
    }
    Ok(result)
}

/// Newest visible unknown-effect notices strictly before `ceiling`, returned
/// in chronological order with a leading pre-epoch overflow notice when more
/// than `MAX_NOTICES` exist. Used by compaction consolidation so effects past
/// the first 16 in an epoch are never dropped.
pub(super) fn latest_before(
    store: &EventStore,
    session: &SessionId,
    ceiling: u64,
) -> Result<Vec<(u64, CodexInputItem)>, UnknownEffectsError> {
    let ceiling = i64::try_from(ceiling).unwrap_or(i64::MAX);
    let visible =
        grapt_store::history_visibility::HistoryVisibility::read(store.connection(), session)?
            .sql("seq");
    let shown = std::collections::BTreeSet::new();
    let (mut items, overflow) =
        collect_window(store, session, &visible, (None, ceiling), false, &shown)?;
    items.reverse();
    let mut result = Vec::with_capacity(items.len() + usize::from(overflow.is_some()));
    if let Some(seq) = overflow {
        result.push(notice_item(seq, PRE_EPOCH_OVERFLOW_NOTICE.to_owned()));
    }
    result.extend(items.into_iter().map(format_notice));
    Ok(result)
}

fn latest_compaction_before(
    store: &EventStore,
    session: &SessionId,
    visible: &str,
    ceiling: i64,
) -> Result<Option<i64>, UnknownEffectsError> {
    store
        .connection()
        .query_row(
            &format!(
                "SELECT max(seq) FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 AND {visible}
                 AND type LIKE 'session.compaction.ended.%' AND seq < ?2"
            ),
            (session.as_str(), ceiling),
            |row| row.get::<_, Option<i64>>(0),
        )
        .map_err(UnknownEffectsError::QueryFailed)
}

fn collect_window(
    store: &EventStore,
    session: &SessionId,
    visible: &str,
    (after, before): (Option<i64>, i64),
    ascending: bool,
    shown: &std::collections::BTreeSet<u64>,
) -> Result<(Vec<FoundEffect>, Option<u64>), UnknownEffectsError> {
    // Every terminal is classified by its decoder: an unreadable row gets an
    // unreadable notice, a readable one only when its effect is unknown.
    let data = grapt_store::stored_terminal::bounded_column("data");
    let order = if ascending { "ASC" } else { "DESC" };
    let after_clause = if after.is_some() { "AND seq > ?3" } else { "" };
    let mut statement = store
        .connection()
        .prepare(&format!(
            "SELECT seq, {data} FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND {visible}
             AND type = 'session.tool.terminal.1' AND seq < ?2 {after_clause}
             ORDER BY seq {order}"
        ))
        .map_err(UnknownEffectsError::Sqlite)?;
    let map_row = |row: &rusqlite::Row<'_>| {
        Ok((
            row.get::<_, i64>(0)?,
            grapt_store::stored_terminal::classify(row, 1)?,
        ))
    };
    let mut rows = if let Some(floor) = after {
        statement.query((session.as_str(), before, floor))
    } else {
        statement.query((session.as_str(), before))
    }
    .map_err(UnknownEffectsError::QueryFailed)?;
    let mut found = Vec::new();
    let mut overflow_seq = None;
    while let Some(row) = rows.next().map_err(UnknownEffectsError::Sqlite)? {
        let (seq, terminal) = map_row(row).map_err(UnknownEffectsError::Sqlite)?;
        let seq = u64::try_from(seq).map_err(UnknownEffectsError::NegativeSequence)?;
        match terminal {
            StoredTerminal::Unreadable { call } => {
                if found.len() >= MAX_NOTICES {
                    overflow_seq = Some(seq);
                    break;
                }
                found.push((seq, call, None, true));
            }
            StoredTerminal::Readable(fact) => {
                if !matches!(
                    fact.outcome(),
                    ToolTerminalOutcome::Failed {
                        reason: grapt_types::ToolFailureReason::EffectUnknown,
                        ..
                    }
                ) || shown.contains(&seq)
                {
                    continue;
                }
                if found.len() >= MAX_NOTICES {
                    overflow_seq = Some(seq);
                    break;
                }
                let nested = nested_start(store, session, &fact)?;
                found.push((seq, Some(fact.call().clone()), nested, false));
            }
        }
    }
    Ok((found, overflow_seq))
}

fn format_notice((seq, call, nested, unreadable): FoundEffect) -> (u64, CodexInputItem) {
    let subject = match (&call, &nested, unreadable) {
        (Some(call), _, true) => format!(
            "Tool call {}, whose recorded outcome is unreadable,",
            bounded(call.as_str())
        ),
        (None, _, _) => "A tool call whose recorded outcome is unreadable".to_owned(),
        (Some(call), Some(nested), false) => format!(
            "Tool {} (call {}, run inside {})",
            bounded(nested.tool().as_str()),
            bounded(call.as_str()),
            bounded(nested.parent().as_str())
        ),
        (Some(call), None, false) => format!("Tool call {}", bounded(call.as_str())),
    };
    notice_item(
        seq,
        format!(
            "[Harness notice: {subject} ended with an unknown effect. It may have partly applied or may still be running. Verify the current state before relying on it; do not repeat it blindly.]"
        ),
    )
}

fn notice_item(seq: u64, content: String) -> (u64, CodexInputItem) {
    // A harness message, like presented mail: an assistant item outside
    // any response would read as part of the preceding one.
    (
        seq,
        CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content,
        }),
    )
}

/// `identity`, cut at a character boundary past the shown bound.
fn bounded(identity: &str) -> std::borrow::Cow<'_, str> {
    if identity.len() <= MAX_SHOWN_IDENTITY_BYTES {
        return identity.into();
    }
    let mut end = MAX_SHOWN_IDENTITY_BYTES;
    while !identity.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &identity[..end]).into()
}

/// The nested start that admitted `fact`'s call, when it ran inside another.
fn nested_start(
    store: &EventStore,
    session: &SessionId,
    fact: &grapt_store::event::session_tool_terminal::ToolTerminalFact,
) -> Result<
    Option<grapt_store::event::session_tool_nested::NestedToolStartedFact>,
    UnknownEffectsError,
> {
    let data: Option<String> = store
        .connection()
        .query_row(
            "SELECT data FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND type = 'session.tool.nested.started.1' AND json_valid(data)
             AND json_extract(data, '$.attempt') = ?2 AND json_extract(data, '$.call') = ?3
             LIMIT 1",
            (
                session.as_str(),
                fact.attempt().as_str(),
                fact.call().as_str(),
            ),
            |row| row.get(0),
        )
        .optional()
        .map_err(UnknownEffectsError::NestedLookupFailed)?;
    data.map(|data| {
        let value = serde_json::from_str(&data).map_err(UnknownEffectsError::NestedStartJson)?;
        grapt_store::event::session_tool_nested::decode(&value)
            .map_err(UnknownEffectsError::CorruptNestedStart)
    })
    .transpose()
}

#[derive(Debug, thiserror::Error)]
pub enum UnknownEffectsError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("unknown effect query failed: {0}")]
    QueryFailed(#[source] rusqlite::Error),
    #[error("unknown effect visibility failed: {0}")]
    Visibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("unknown effect nested lookup failed: {0}")]
    NestedLookupFailed(#[source] rusqlite::Error),
    #[error("unknown effect has negative sequence")]
    NegativeSequence(#[source] std::num::TryFromIntError),
    #[error("nested start is not JSON")]
    NestedStartJson(#[source] serde_json::Error),
    #[error("nested start is corrupt")]
    CorruptNestedStart(#[source] grapt_store::event::session_tool_terminal::PayloadError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_store::{AggregateId, AppendInput, Appended};
    use grapt_types::{EventId, EventVersion};

    fn append_event(
        store: &mut EventStore,
        session: &SessionId,
        writer: grapt_store::FencedWriter,
        id: &str,
        kind_name: &'static str,
        version: u32,
        data: &serde_json::Value,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let id: EventId = id.parse()?;
        let version = EventVersion::new(version).ok_or("version")?;
        let (appended, pending) = store.append(
            AppendInput {
                id: &id,
                aggregate: AggregateId::Session(session.clone()),
                writer,
                kind_name,
                version,
                created_ms: 1,
                data,
            },
            &mut [],
        )?;
        pending.discard();
        Ok(match appended {
            Appended::Committed { seq } | Appended::Idempotent { seq } => seq,
        })
    }

    fn append_unknown(
        store: &mut EventStore,
        session: &SessionId,
        writer: grapt_store::FencedWriter,
        label: &str,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        append_event(
            store,
            session,
            writer,
            &format!("evt_u_{label}"),
            "session.tool.terminal",
            1,
            &serde_json::json!({
                "attempt": "att_1",
                "call": format!("call_{label}"),
                "outcome": {"kind": "failed", "reason": "effect_unknown"}
            }),
        )
    }

    #[test]
    fn seventeenth_unknown_effect_preserves_oldest_sixteen_verbatim_and_appends_overflow(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut store = EventStore::open_in_memory()?;
        let session: SessionId = "ses_unknown_freeze".parse()?;
        let aggregate = AggregateId::Session(session.clone());
        store.elect_writer(&aggregate)?;
        let writer = store.fencing_token(&aggregate)?;
        let mut seqs = Vec::new();
        for index in 0..18 {
            seqs.push(append_unknown(
                &mut store,
                &session,
                writer,
                &format!("u_{index}"),
            )?);
        }
        let empty = std::collections::BTreeSet::new();
        let at16 = notices(&store, &session, seqs[15] + 1, &empty)?;
        let at17 = notices(&store, &session, seqs[16] + 1, &empty)?;
        let at18 = notices(&store, &session, u64::MAX, &empty)?;

        assert_eq!(at16.len(), 16);
        assert_eq!(at17.len(), 17);
        assert_eq!(&at17[..16], &at16[..]);
        assert_eq!(at17[16].0, seqs[16]);
        assert_eq!(
            at17[16].1,
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: OVERFLOW_NOTICE.to_owned(),
            })
        );
        // An 18th unknown effect mutates neither the frozen 16 nor the tail summary.
        assert_eq!(at18, at17);
        Ok(())
    }

    #[test]
    fn compaction_reselects_newest_pre_epoch_and_opens_frozen_in_epoch_window(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut store = EventStore::open_in_memory()?;
        let session: SessionId = "ses_unknown_epoch".parse()?;
        let aggregate = AggregateId::Session(session.clone());
        store.elect_writer(&aggregate)?;
        let writer = store.fencing_token(&aggregate)?;
        let mut pre = Vec::new();
        for i in 0..18 {
            pre.push(append_unknown(
                &mut store,
                &session,
                writer,
                &format!("pre_{i}"),
            )?);
        }
        append_event(
            &mut store,
            &session,
            writer,
            "evt_compact_1",
            "session.compaction.ended",
            1,
            &serde_json::json!({"sessionID": session.as_str(), "reason": "auto", "text": "s"}),
        )?;
        let mut post = Vec::new();
        for i in 0..18 {
            post.push(append_unknown(
                &mut store,
                &session,
                writer,
                &format!("post_{i}"),
            )?);
        }
        let empty = std::collections::BTreeSet::new();
        let at_post1 = notices(&store, &session, post[0] + 1, &empty)?;
        let at_post17 = notices(&store, &session, post[16] + 1, &empty)?;
        let at_post18 = notices(&store, &session, u64::MAX, &empty)?;

        // Pre-epoch carries pre-overflow at pre[1] + newest 16 pre[2..18], then post[0] unstarved.
        assert_eq!(at_post1.len(), 18);
        assert_eq!(at_post1[0].0, pre[1]);
        assert_eq!(at_post1[1].0, pre[2]);
        assert_eq!(at_post1[16].0, pre[17]);
        assert_eq!(at_post1[17].0, post[0]);
        // Within the new epoch, pre-epoch + oldest-16 post-epoch stay frozen; 17th appends tail overflow; 18th is identical.
        assert_eq!(&at_post17[..18], &at_post1[..]);
        assert_eq!(at_post17.len(), 34);
        assert_eq!(at_post17[33].0, post[16]);
        assert_eq!(at_post18, at_post17);
        Ok(())
    }

    #[test]
    fn rewound_unknown_effects_never_occupy_slots_or_appear(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut store = EventStore::open_in_memory()?;
        let session: SessionId = "ses_unknown_rewind".parse()?;
        let aggregate = AggregateId::Session(session.clone());
        store.elect_writer(&aggregate)?;
        let writer = store.fencing_token(&aggregate)?;
        append_event(
            &mut store,
            &session,
            writer,
            "evt_prompt_1",
            "session.input.promoted",
            1,
            &serde_json::json!({"sessionID": session.as_str(), "inputID": "msg_p1"}),
        )?;
        for i in 0..18 {
            append_unknown(&mut store, &session, writer, &format!("rewound_{i}"))?;
        }
        append_event(
            &mut store,
            &session,
            writer,
            "evt_rewind_1",
            "session.revert.committed",
            1,
            &serde_json::json!({"sessionID": session.as_str(), "to": "msg_p1"}),
        )?;
        let fresh = append_unknown(&mut store, &session, writer, "after_rewind")?;
        let empty = std::collections::BTreeSet::new();
        let found = notices(&store, &session, u64::MAX, &empty)?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, fresh);
        Ok(())
    }
}
