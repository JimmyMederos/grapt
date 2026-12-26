//! Assemble selected durable rows, retaining named omissions.
use super::MessageHistory;
use crate::history::kinds::{classify_row, is_request_cache_kind, transcript_kind, TranscriptKind};
use crate::history::model::{CommittedPosition, HistoryError, HistoryRow};
use crate::history::omission::{HistoryOmission, HistoryOmissionClass};
use crate::history::read_contract::{HistoryReadError, MAX_HISTORY_DATA_BYTES};
use grapt_types::{EventId, SessionId};

/// Folds the rows one bounded read already selected into the message
/// history. A row this fold OWNS that cannot be classified or decoded is
/// recorded as an omission and skipped: one bad row costs that item, never
/// the whole transcript. The whole-window bounds still refuse — dropping
/// unbounded rows with no marker would be the truncation this read exists
/// to prevent — and a structural contradiction still refuses in the fold.
pub(in crate::history) fn assemble_history(
    session: &SessionId,
    rows: &[(String, i64, i64, String, Option<String>)],
    window_data_bound: Option<usize>,
) -> Result<MessageHistory, HistoryReadError> {
    let mut history = MessageHistory::default();
    let mut window_bytes = 0usize;
    for (event, seq, created_ms, versioned, data) in rows {
        if is_request_cache_kind(versioned) {
            continue;
        }
        let corrupt = |kind: &str, reason: String| HistoryReadError::Corrupt {
            session: session.as_str().to_owned(),
            seq: *seq,
            kind: kind.to_owned(),
            reason,
        };
        // Only an OWNED row may become a named gap or a refusal: evidence
        // at a coordinate it cannot locate leaves the binding absent, as an
        // undecodable terminal already does, and another cluster's row is
        // not this fold's business.
        let kind = transcript_kind(versioned);
        let owned = kind == TranscriptKind::Owned;
        let omitted_at = match u64::try_from(*seq) {
            Ok(seq) => seq,
            Err(_) if !owned => continue,
            Err(_) => return Err(corrupt(versioned, format!("the stored sequence is {seq}"))),
        };
        let data = match data {
            Some(data) => data,
            // Withheld evidence leaves the binding absent rather than
            // naming a gap whose kind this fold does not own.
            None if !owned => continue,
            None => {
                // The cell was withheld by the byte bound. One row over the
                // bound is a readable history with one named gap; the
                // readers already distinguish capacity from failure, and a
                // single row is exactly the case that used to brick the
                // whole read.
                let detail = match window_data_bound {
                    Some(limit) => {
                        format!("the stored data exceeds the {limit}-byte window bound")
                    }
                    // A whole-session fold withholds the same cells at its
                    // own fixed bound; naming `usize::MAX` here would
                    // invent a bound no reader applies.
                    None => format!(
                        "the stored data exceeds the {MAX_HISTORY_DATA_BYTES}-byte read bound"
                    ),
                };
                history.omit(HistoryOmission {
                    seq: omitted_at,
                    kind: versioned.clone(),
                    class: HistoryOmissionClass::Oversized,
                    detail,
                });
                continue;
            }
        };
        if let Some(limit) = window_data_bound {
            window_bytes = window_bytes.saturating_add(data.len());
            if window_bytes > limit {
                return Err(HistoryReadError::WindowDataTooLong {
                    session: session.as_str().to_owned(),
                    limit,
                });
            }
        }
        // Unrelated data still consumes the window budget, but the transcript
        // never needs its JSON. Accounting has its own event identity checks.
        if kind == TranscriptKind::Unrelated {
            continue;
        }
        let row = match classify_row(versioned, *seq, data) {
            Ok(Some(row)) => row,
            Ok(None) => continue,
            // Every other unreadable owned row is a named gap; only the
            // coordinate, validated above, still refuses.
            Err((kind, reason)) => {
                history.omit(HistoryOmission {
                    seq: omitted_at,
                    kind,
                    class: HistoryOmissionClass::Unclassified,
                    detail: reason.to_string(),
                });
                continue;
            }
        };
        let (name, version, seq, value) = (row.name, row.version, row.seq, row.value);
        let event = match event.parse::<EventId>() {
            Ok(event) => event,
            // A committed position belongs to the rows this fold renders:
            // an unowned row is not this transcript's gap.
            Err(_) if !owned => continue,
            Err(_) => {
                history.omit(HistoryOmission {
                    seq: omitted_at,
                    kind: name.to_owned(),
                    class: HistoryOmissionClass::Unclassified,
                    detail: format!("the stored event identity {event:?} is invalid"),
                });
                continue;
            }
        };
        let applied = history.apply_committed(
            HistoryRow {
                seq,
                kind_name: name,
                kind_version: version,
                data: &value,
            },
            Some(CommittedPosition {
                event,
                seq,
                created_ms: *created_ms,
            }),
        );
        if let Err(error) = applied {
            // An undecodable payload is recorded by the fold itself and
            // already skipped. Anything else is a structural contradiction
            // the transcript cannot be read through, so it keeps refusing.
            if !matches!(error, HistoryError::Payload { .. }) {
                return Err(corrupt(name, error.to_string()));
            }
        }
    }
    Ok(history)
}
