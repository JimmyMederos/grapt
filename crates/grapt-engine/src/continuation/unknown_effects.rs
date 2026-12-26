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

/// The oldest unknown effects stay frozen in chronological order so later
/// unknown effects never evict or mutate the warm prefix. Past this bound, a
/// single bounded overflow summary notice is emitted at the tail. Shown rows
/// never count against it: an unknown effect whose output a row already
/// carries is warned by that row.
const MAX_NOTICES: usize = 16;

const OVERFLOW_NOTICE: &str = "[Harness notice: Additional unknown effects occurred after the 16 listed above and are not individually listed. They may have partly applied or may still be running. Verify the current state before relying on recent tool calls; do not repeat them blindly.]";

/// Identities are stored text of any length. A notice shows at most this many
/// bytes of each, then an ellipsis, so no notice can outgrow the request.
const MAX_SHOWN_IDENTITY_BYTES: usize = 128;

/// `(seq, notice)` for each unknown terminal before `ceiling` whose own seq
/// is not already a row in `shown`.
pub fn notices(
    store: &EventStore,
    session: &SessionId,
    ceiling: u64,
    shown: &std::collections::BTreeSet<u64>,
) -> Result<Vec<(u64, CodexInputItem)>, UnknownEffectsError> {
    let ceiling = i64::try_from(ceiling).unwrap_or(i64::MAX);
    // Every terminal is classified by its decoder: an unreadable row gets an
    // unreadable notice, a readable one only when its effect is unknown.
    let data = grapt_store::stored_terminal::bounded_column("data");
    let mut statement = store
        .connection()
        .prepare(&format!(
            "SELECT seq, {data} FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1
             AND type = 'session.tool.terminal.1' AND seq < ?2
             ORDER BY seq ASC"
        ))
        .map_err(UnknownEffectsError::Sqlite)?;
    let rows = statement
        .query_map((session.as_str(), ceiling), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                grapt_store::stored_terminal::classify(row, 1)?,
            ))
        })
        .map_err(UnknownEffectsError::QueryFailed)?;
    // Streams oldest first and stops at the first unshown effect past the
    // bound, freezing the oldest-16 prefix and anchoring the single tail
    // overflow summary at the first omitted sequence so later unknown effects
    // never evict or mutate earlier notices.
    let mut found = Vec::new();
    let mut overflow_seq = None;
    for row in rows {
        let (seq, terminal) = row.map_err(UnknownEffectsError::Sqlite)?;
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
    let mut result: Vec<(u64, CodexInputItem)> = found
        .into_iter()
        .map(|(seq, call, nested, unreadable)| {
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
            // A harness message, like presented mail: an assistant item outside
            // any response would read as part of the preceding one.
            let item = CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: format!(
                    "[Harness notice: {subject} ended with an unknown effect. It may have partly applied or may still be running. Verify the current state before relying on it; do not repeat it blindly.]"
                ),
            });
            (seq, item)
        })
        .collect();
    if let Some(seq) = overflow_seq {
        result.push((
            seq,
            CodexInputItem::Message(InputMessage {
                role: MessageRole::User,
                content: OVERFLOW_NOTICE.to_owned(),
            }),
        ));
    }
    Ok(result)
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

    #[test]
    fn seventeenth_unknown_effect_preserves_oldest_sixteen_verbatim_and_appends_overflow(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut store = EventStore::open_in_memory()?;
        let session: SessionId = "ses_unknown_freeze".parse()?;
        let aggregate = AggregateId::Session(session.clone());
        store.elect_writer(&aggregate)?;
        let writer = store.fencing_token(&aggregate)?;
        let version = EventVersion::new(1).ok_or("version")?;
        let mut seqs = Vec::new();
        for index in 0..18 {
            let id: EventId = format!("evt_unknown_{index}").parse()?;
            let data = serde_json::json!({
                "attempt": "att_1",
                "call": format!("call_u_{index}"),
                "outcome": {"kind": "failed", "reason": "effect_unknown"}
            });
            let (appended, pending) = store.append(
                AppendInput {
                    id: &id,
                    aggregate: aggregate.clone(),
                    writer,
                    kind_name: "session.tool.terminal",
                    version,
                    created_ms: i64::from(index) + 1,
                    data: &data,
                },
                &mut [],
            )?;
            pending.discard();
            let seq = match appended {
                Appended::Committed { seq } | Appended::Idempotent { seq } => seq,
            };
            seqs.push(seq);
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
}
