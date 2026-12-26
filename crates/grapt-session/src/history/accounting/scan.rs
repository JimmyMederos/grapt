//! Fold a bounded accounting scan over stored history rows.
use super::AccountingError;
use super::{cache_refresh, compaction, request_cache};
use crate::history::accounting_model::{
    AccountingSnapshot, MAX_ACCOUNTING_ATTEMPTS, MAX_ACCOUNTING_BYTES,
};
use crate::history::fold::MessageHistory;
use crate::history::kinds::classify_row;
use crate::history::model::{CommittedPosition, HistoryRow};
use grapt_store::event::session_message;
use grapt_types::{EventId, PhysicalAttemptId, SessionId};
use serde_json::Value;
use std::collections::HashMap;

pub(super) struct Scan {
    pub(super) history: MessageHistory,
    pub(super) blocks: HashMap<PhysicalAttemptId, CommittedPosition>,
    pub(super) compactions: compaction::Calls,
    pub(super) refreshes: cache_refresh::Refreshes,
    pub(super) requests: request_cache::Requests,
    pub(super) snapshot: AccountingSnapshot,
    pub(super) after: Option<i64>,
}

impl Scan {
    pub(super) fn new(session: SessionId, bytes_read: usize) -> Self {
        Self {
            history: MessageHistory::default(),
            blocks: HashMap::new(),
            compactions: compaction::Calls::default(),
            refreshes: cache_refresh::Refreshes::default(),
            requests: request_cache::Requests::default(),
            snapshot: AccountingSnapshot {
                session,
                last_seq: None,
                events_read: 0,
                bytes_read,
                enumeration_complete: false,
                operational_coverage_complete: false,
                attempts: Vec::new(),
            },
            after: None,
        }
    }

    pub(super) fn apply(&mut self, row: &rusqlite::Row<'_>) -> Result<(), AccountingError> {
        let (seq, created, event, kind, data) = read_row(row)?;
        self.snapshot.bytes_read = self
            .snapshot
            .bytes_read
            .checked_add(event.len() + kind.len() + data.len())
            .ok_or(AccountingError::Bound("accounting input byte overflow"))?;
        if self.snapshot.bytes_read > MAX_ACCOUNTING_BYTES {
            return Err(AccountingError::Bound("accounting input exceeds 64 MiB"));
        }
        if self.after.is_some_and(|held| seq <= held) {
            return Err(row_error(seq, &kind, "the sequence did not advance"));
        }
        self.snapshot.events_read += 1;
        if let Ok(seq) = u64::try_from(seq) {
            self.snapshot.last_seq = Some(seq);
        }
        self.after = Some(seq);
        self.apply_fact(seq, created, &event, &kind, &data)
    }

    /// Provider calls that opened no message.
    fn calls(&self) -> usize {
        self.compactions.len() + self.refreshes.len()
    }

    fn apply_fact(
        &mut self,
        seq: i64,
        created: i64,
        event: &str,
        kind: &str,
        data: &str,
    ) -> Result<(), AccountingError> {
        if request_cache::owns(kind) {
            let position =
                u64::try_from(seq).map_err(|_| row_error(seq, kind, "negative sequence"))?;
            self.requests
                .apply(kind, data, position, created)
                .map_err(|source| super::row_source(seq, kind, source))?;
            return Ok(());
        }
        let committed = || {
            Ok::<_, AccountingError>(CommittedPosition {
                event: event
                    .parse::<EventId>()
                    .map_err(|_| row_error(seq, kind, "invalid event identity"))?,
                seq: u64::try_from(seq).map_err(|_| row_error(seq, kind, "negative sequence"))?,
                created_ms: created,
            })
        };
        if cache_refresh::owns(kind) {
            self.refreshes
                .apply(kind, data, committed()?)
                .map_err(|source| super::row_source(seq, kind, source))?;
            return check_attempt_bound(&self.history, self.calls());
        }
        if compaction::owns(kind) {
            let position = committed()?;
            let attempt = self
                .compactions
                .apply(kind, data, position)
                .map_err(|source| super::row_source(seq, kind, source))?;
            self.requests.note_attempt(&attempt);
            check_attempt_bound(&self.history, self.calls())?;
            return Ok(());
        }
        // The owner decides what is read, skipped or corrupt; rows it
        // skips (other eras, unowned kinds) are skipped here too.
        let Some(row) = classify_row(kind, seq, data)
            .map_err(|(kind, source)| super::row_source(seq, &kind, source))?
        else {
            return Ok(());
        };
        let event = event
            .parse::<EventId>()
            .map_err(|_| row_error(seq, row.name, "the stored event identity is invalid"))?;
        let position = CommittedPosition {
            event,
            seq: row.seq,
            created_ms: created,
        };
        if row.name == "session.assistant-message.opened" && matches!(row.version, 1 | 2) {
            let fact = if row.version == 2 {
                session_message::decode_opened_v2(&row.value)
            } else {
                session_message::decode_opened(&row.value)
            }
            .map_err(|source| super::row_source(seq, row.name, source))?;
            self.requests
                .note_assistant_attempt(fact.attempt(), row.seq);
        }
        // Existing owner fold validates identities, versions and duplicate terminals.
        self.history
            .apply_committed(
                HistoryRow {
                    seq: row.seq,
                    kind_name: row.name,
                    kind_version: row.version,
                    data: &row.value,
                },
                Some(position.clone()),
            )
            .map_err(|source| super::row_source(seq, row.name, source))?;
        if row.name == "session.content-block.opened" && row.version == 1 {
            let fact = session_message::decode_block_opened(&row.value)
                .map_err(|source| super::row_source(seq, row.name, source))?;
            self.requests
                .note_assistant_attempt(fact.attempt(), row.seq);
            self.blocks
                .entry(fact.attempt().clone())
                .or_insert(position);
        }
        if row.name == "session.usage.observed" && matches!(row.version, 1 | 2) {
            // The history owner has validated both usage eras above.
            let attempt = row
                .value
                .get("attempt")
                .and_then(Value::as_str)
                .and_then(PhysicalAttemptId::new)
                .ok_or_else(|| row_error(seq, row.name, "invalid usage attempt"))?;
            self.requests.note_assistant_attempt(&attempt, row.seq);
        }
        if self
            .history
            .usage_attempts()
            .any(|(_, values)| values.len() > 64)
        {
            return Err(row_error(
                seq,
                row.name,
                "an attempt exceeds 64 usage observations",
            ));
        }
        check_attempt_bound(&self.history, self.calls())?;
        Ok(())
    }
}

type StoredRow = (i64, i64, String, String, String);

fn read_row(row: &rusqlite::Row<'_>) -> Result<StoredRow, AccountingError> {
    let seq: i64 = row.get(0).map_err(|source| AccountingError::Column {
        column: super::UnreadableColumn::Sequence,
        source,
    })?;
    let created: i64 = row.get(1).map_err(|source| AccountingError::Column {
        column: super::UnreadableColumn::Time,
        source,
    })?;
    let event: Option<String> = row.get(2).map_err(|source| AccountingError::Column {
        column: super::UnreadableColumn::EventId,
        source,
    })?;
    let kind: Option<String> = row.get(3).map_err(|source| AccountingError::Column {
        column: super::UnreadableColumn::EventKind,
        source,
    })?;
    let data: Option<String> = row.get(4).map_err(|source| AccountingError::Column {
        column: super::UnreadableColumn::EventData,
        source,
    })?;
    let (Some(event), Some(kind), Some(data)) = (event, kind, data) else {
        return Err(row_error(
            seq,
            "unbounded row",
            "identity, kind or data exceeds its byte bound or is null",
        ));
    };
    Ok((seq, created, event, kind, data))
}

pub(super) fn check_attempt_bound(
    history: &MessageHistory,
    calls: usize,
) -> Result<(), AccountingError> {
    if calls + history.attempt_count() > MAX_ACCOUNTING_ATTEMPTS {
        return Err(AccountingError::AttemptBound(MAX_ACCOUNTING_ATTEMPTS));
    }
    Ok(())
}

fn row_error(seq: i64, kind: &str, reason: &'static str) -> AccountingError {
    AccountingError::InvalidRow {
        seq,
        kind: kind.to_owned(),
        reason,
    }
}
