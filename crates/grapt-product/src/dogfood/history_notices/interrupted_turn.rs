//! A turn a service stop cut short, as one system row for the user.
//!
//! The row is history, never an instruction: the provider does not read it. It
//! lives here rather than in `history_notices::append` because that function is
//! a legacy size exception that may not grow.
use serde_json::json;

use super::{message_id, system_row, HistoryNoticeError, IndexedRow};

/// Append the interrupted-turn rows, oldest first.
pub(super) fn append(
    rows: &mut Vec<IndexedRow>,
    turns: Vec<grapt_session::interrupted_turn::InterruptedTurn>,
) -> Result<(), HistoryNoticeError> {
    for turn in turns {
        let id = message_id(
            &turn.position,
            HistoryNoticeError::MissingInterruptedTurnPrefix,
        )?;
        let raw = message(&id, turn.position.created_ms, &turn)?;
        rows.push(IndexedRow::rendered(turn.position.seq, id, raw));
    }
    Ok(())
}

/// One row: what stopped the turn, and the action that actually continues it.
fn message(
    id: &str,
    created: i64,
    turn: &grapt_session::interrupted_turn::InterruptedTurn,
) -> Result<String, HistoryNoticeError> {
    let mut metadata = json!({
        "interruptedTurn": true,
        "executionID": turn.execution.as_str(),
        "messageID": turn.input.as_str(),
    });
    if turn.resume == grapt_session::interrupted_turn::Resume::Resumable {
        metadata["resumable"] = serde_json::Value::Bool(true);
    }
    system_row(json!({
        "type": "system",
        "id": id,
        "metadata": metadata,
        "time": {"created": created},
        "text": turn.text(),
    }))
}
