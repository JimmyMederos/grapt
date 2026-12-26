//! Select a complete recent suffix without fetching any more artifacts.

use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::inbox::{ExposedStore, Inbox};
use grapt_types::SessionId;

use crate::continuation::admission;
use crate::continuation::rows::{
    context_item_bytes, context_item_sizes, ContextBytes, MAX_CONTEXT_IMAGE_BYTES,
    MAX_CONTEXT_ITEMS, MAX_CONTINUATION_ROWS, MAX_REQUEST_IMAGES,
};

/// A small exact safety net beside the summary and original user messages.
pub const TOKEN_BUDGET: u64 = 8_000;

/// Newest-first bounded retention (Apache-2.0).
/// Grapt retains whole exchanges so calls keep their outputs.
pub fn cut<S: ExposedStore>(
    (inbox, session): (&Inbox<S>, &SessionId),
    (rows, summary): (&[(u64, CodexInputItem)], Option<&str>),
    (current, head): (u64, u64),
    candidates: impl Iterator<Item = u64>,
    max_units: usize,
) -> Result<Option<u64>, WorkingSetError> {
    // One indexed probe replaces a COUNT for every candidate. A tail opening
    // at or before the 1251st newest event would exceed the existing ceiling.
    let head = i64::try_from(head).map_err(WorkingSetError::HeadOutOfRange)?;
    let event_floor: Option<i64> = inbox
        .store()
        .connection()
        .query_row(
            "SELECT (SELECT seq FROM event
         WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND seq <= ?2
         ORDER BY seq DESC LIMIT 1 OFFSET 1250)",
            (session.as_str(), head),
            |row| row.get(0),
        )
        .map_err(WorkingSetError::UnreadableTail)?;
    let mut removable = rows.iter().filter(|(seq, _)| *seq != current).try_fold(
        summary.map_or(0, str::len),
        |bytes, (_, item)| {
            bytes
                .checked_add(context_item_bytes(item))
                .ok_or(WorkingSetError::SizeOverflow)
        },
    )?;
    let mut rows_rev = rows.iter().rev().peekable();
    let (mut bytes, mut units, mut items, mut calls, mut inputs) =
        (ContextBytes::default(), 0usize, 0usize, 0usize, 0usize);
    let mut selected = None;
    for cut in candidates {
        let sql_cut = i64::try_from(cut).map_err(WorkingSetError::CutOutOfRange)?;
        if event_floor.is_some_and(|floor| sql_cut <= floor) {
            break;
        }
        while rows_rev.peek().is_some_and(|(seq, _)| *seq >= cut) {
            let Some((seq, item)) = rows_rev.next() else {
                break;
            };
            let sizes = context_item_sizes(item);
            let total = sizes.total();
            bytes = bytes.saturating_add(sizes);
            let charge = admission::item_charge(item).map_err(WorkingSetError::ChargeFailed)?;
            units = units.saturating_add(
                usize::try_from(charge).map_err(WorkingSetError::ChargeOutOfRange)?,
            );
            items += 1;
            calls += usize::from(matches!(
                item,
                CodexInputItem::ToolCall { .. } | CodexInputItem::TextToolCall { .. }
            ));
            inputs += usize::from(matches!(
                item,
                CodexInputItem::Message(InputMessage {
                    role: MessageRole::User,
                    ..
                })
            ));
            if *seq != current {
                removable = removable
                    .checked_sub(total)
                    .ok_or(WorkingSetError::SizeRegressed)?;
            }
        }
        if units > max_units
            || bytes.text > 32 * 1024
            || bytes.images > MAX_CONTEXT_IMAGE_BYTES / 4
            || bytes.image_count > MAX_REQUEST_IMAGES / 4
            || items > MAX_CONTEXT_ITEMS / 4
            || calls > MAX_CONTINUATION_ROWS / 4
            || inputs > MAX_CONTINUATION_ROWS / 4
        {
            break;
        }
        // Keep some real prefix for the summary; a tail of the whole window
        // cannot make compaction progress.
        if removable == 0 {
            break;
        }
        selected = Some(cut);
    }
    Ok(selected)
}

#[derive(Debug, thiserror::Error)]
pub enum WorkingSetError {
    #[error("tail head exceeds SQLite range")]
    HeadOutOfRange(#[source] std::num::TryFromIntError),
    #[error("tail cut exceeds SQLite range")]
    CutOutOfRange(#[source] std::num::TryFromIntError),
    #[error("working-set charge exceeds usize")]
    ChargeOutOfRange(#[source] std::num::TryFromIntError),
    #[error("tail event bound is unreadable: {0}")]
    UnreadableTail(#[source] rusqlite::Error),
    #[error("working-set charge failed: {0:?}")]
    ChargeFailed(grapt_types::ContextFailure),
    #[error("working-set size overflowed")]
    SizeOverflow,
    #[error("working-set size regressed")]
    SizeRegressed,
}
