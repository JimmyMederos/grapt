//! Bounded accounting view owned by Session history, not by a product SQL copy.
#[derive(Debug, thiserror::Error)]
pub enum AccountingError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Fork(#[from] crate::fork_boundary::ReadError),
    #[error("{0}")]
    History(#[from] super::HistoryError),
    #[error("{0}")]
    Usage(#[from] grapt_types::usage::UsageReconciliationError),
    #[error("{0}")]
    Message(#[from] grapt_store::event::session_message::PayloadError),
    #[error("{0}")]
    Bound(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    #[error("{0}")]
    MissingHistory(&'static str),
    #[error("{0}")]
    Unsupported(&'static str),

    #[error("{0}")]
    StoreLedger(#[source] grapt_store::provider_attempt_accounting::AttemptAccountingError),
    #[error("accounting snapshot query failed: {0}")]
    Prepare(#[source] rusqlite::Error),
    #[error("accounting snapshot read failed: {0}")]
    Query(#[source] rusqlite::Error),
    #[error("accounting row read failed: {0}")]
    Read(#[source] rusqlite::Error),
    #[error("{column}")]
    Column {
        column: UnreadableColumn,
        #[source]
        source: rusqlite::Error,
    },
    #[error("accounting exceeds {0} attempts")]
    AttemptBound(usize),
    #[error("accounting row at seq {seq} ({kind}): {reason}")]
    InvalidRow {
        seq: i64,
        kind: String,
        reason: &'static str,
    },
    #[error("accounting row at seq {seq} ({kind}): {source}")]
    Row {
        seq: i64,
        kind: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("compaction call payload is not JSON")]
    CompactionJson(#[source] serde_json::Error),
    #[error("{0}")]
    CompactionPayload(#[source] grapt_store::event::compaction_call::CompactionCallError),
    #[error("request cache payload is not JSON")]
    RequestCacheJson(#[source] serde_json::Error),
    #[error("{0}")]
    RequestCachePayload(#[source] grapt_store::event::request_cache::RequestCacheDecodeError),
    #[error("{0}")]
    CacheRefresh(#[from] cache_refresh::RefreshRowError),
}

#[derive(Debug, thiserror::Error)]
pub enum UnreadableColumn {
    #[error("accounting sequence is not an integer")]
    Sequence,
    #[error("accounting timestamp is not an integer")]
    Time,
    #[error("accounting event identity is unreadable")]
    EventId,
    #[error("accounting event kind is unreadable")]
    EventKind,
    #[error("accounting event data is unreadable")]
    EventData,
}

fn row_source(
    seq: i64,
    kind: &str,
    source: impl std::error::Error + Send + Sync + 'static,
) -> AccountingError {
    AccountingError::Row {
        seq,
        kind: kind.to_owned(),
        source: Box::new(source),
    }
}

use super::fold::MessageHistory;
use super::store::SessionHistoryStore;
use grapt_types::SessionId;

use super::accounting_model::ROW_BYTES;
pub use super::accounting_model::{
    AccountingAttempt, AccountingOperation, AccountingRequest, AccountingSnapshot,
    MAX_ACCOUNTING_ATTEMPTS, MAX_ACCOUNTING_BYTES, MAX_ACCOUNTING_ROWS,
};
mod cache_refresh;
mod compaction;
mod dispatch;
mod inherited;
mod request_cache;
mod scan;
pub use cache_refresh::RefreshRowError;
use scan::Scan;

const PAGE_ROWS: usize = 1024;

impl SessionHistoryStore<'_> {
    /// When the Session's newest durable event was recorded, read through the
    /// sequence index without scanning its history. `None` when it has none.
    pub fn last_event_ms(
        source: &grapt_store::read_snapshot::ReadSnapshot<'_>,
        session: &SessionId,
    ) -> Result<Option<i64>, AccountingError> {
        let mut statement = source
            .prepare(
                "SELECT created FROM event WHERE aggregate_family = 'session'
                 AND aggregate_id = ?1 ORDER BY seq DESC LIMIT 1",
            )
            .map_err(AccountingError::Prepare)?;
        let mut rows = statement
            .query([session.as_str()])
            .map_err(AccountingError::Query)?;
        match rows.next().map_err(AccountingError::Read)? {
            Some(row) => row
                .get::<_, i64>(0)
                .map(Some)
                .map_err(|source| AccountingError::Column {
                    column: UnreadableColumn::Time,
                    source,
                }),
            None => Ok(None),
        }
    }

    /// The store-owned capability holds one read transaction across all keyset pages.
    /// No cursor escapes its snapshot; an interrupted read restarts from scratch.
    pub fn accounting_snapshot(
        source: &grapt_store::read_snapshot::ReadSnapshot<'_>,
        session: &SessionId,
    ) -> Result<AccountingSnapshot, AccountingError> {
        if session.as_str().len() > 128 {
            return Err(AccountingError::Bound(
                "accounting session identity exceeds 128 bytes",
            ));
        }
        let ledger = grapt_store::provider_attempt_accounting::read(
            source,
            session,
            grapt_store::AttemptRecordCeiling::new(
                std::num::NonZeroU32::new(65536)
                    .ok_or(AccountingError::Bound("accounting record bound"))?,
            ),
            MAX_ACCOUNTING_ATTEMPTS,
        )
        .map_err(AccountingError::StoreLedger)?;
        let mut scan = Scan::new(session.clone(), ledger.bytes_read);
        let parent = inherited::read(source, session, &mut scan.snapshot)?;
        loop {
            // The first page must include every sequence, including corrupt
            // negative values. Later pages need a range seek, not a nullable
            // predicate that rescans the prefix and spends Store's VM budget.
            let query = if scan.after.is_some() {
                "SELECT seq, created,
                    CASE WHEN length(CAST(id AS BLOB)) <= 128 THEN id END,
                    CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
                    CASE WHEN length(CAST(data AS BLOB)) <= ?4 THEN data END
                 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 AND seq > ?2 ORDER BY seq LIMIT ?3"
            } else {
                "SELECT seq, created,
                    CASE WHEN length(CAST(id AS BLOB)) <= 128 THEN id END,
                    CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
                    CASE WHEN length(CAST(data AS BLOB)) <= ?4 THEN data END
                 FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
                 ORDER BY seq LIMIT ?3"
            };
            let mut statement = source.prepare(query).map_err(AccountingError::Prepare)?;
            let mut rows = statement
                .query(rusqlite::params![
                    session.as_str(),
                    scan.after,
                    PAGE_ROWS as i64,
                    ROW_BYTES as i64
                ])
                .map_err(AccountingError::Query)?;
            let mut page_rows = 0;
            while let Some(row) = rows.next().map_err(AccountingError::Read)? {
                if scan.snapshot.events_read == MAX_ACCOUNTING_ROWS {
                    return finish(scan, ledger, &parent);
                }
                scan.apply(row)?;
                page_rows += 1;
            }
            if page_rows < PAGE_ROWS {
                scan.snapshot.enumeration_complete = true;
                return finish(scan, ledger, &parent);
            }
        }
    }
}

fn finish(
    scan: Scan,
    ledger: grapt_store::provider_attempt_accounting::ProviderAttemptAccounting,
    parent: &MessageHistory,
) -> Result<AccountingSnapshot, AccountingError> {
    let Scan {
        history,
        blocks,
        compactions,
        refreshes,
        requests,
        mut snapshot,
        ..
    } = scan;
    if snapshot.events_read == 0 {
        return Err(AccountingError::MissingHistory(
            "accounting Session has no durable events",
        ));
    }
    let inherited = inherited::identities(parent, &history)?;
    if ledger
        .attempts
        .iter()
        .any(|attempt| inherited.contains(attempt.record.receipt().attempt()))
    {
        return Err(AccountingError::Conflict(
            "child dispatch reuses an inherited Physical Attempt",
        ));
    }
    let mut identities: Vec<_> = history
        .attempts()
        .filter(|id| !inherited.contains(*id))
        .cloned()
        .collect();
    identities.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    for attempt in identities {
        let opening = history.opening_for(&attempt);
        let step = opening
            .map(|opened| opened.step)
            .or_else(|| requests.step(&attempt));
        // A message's initial model does not prove the model of a later retry.
        let exact_opening = opening.filter(|opened| opened.attempt == attempt);
        let usage = grapt_types::usage::reconcile_recorded_usage(history.usage_for(&attempt))?;
        snapshot.attempts.push(AccountingAttempt {
            terminal_observed: step.is_some_and(|s| history.step_terminal(s).is_some()),
            operation: AccountingOperation::Assistant,
            send_permitted: false,
            unbilled: false,
            request_cache: None,
            selection: exact_opening.and_then(|opened| opened.selection.clone()),
            opening: exact_opening.and_then(|opened| opened.committed.clone()),
            first_block: blocks.get(&attempt).cloned(),
            step_terminal: step.and_then(|s| history.step_terminal(s).cloned()),
            completed_at: step.and_then(|s| history.completion_at(s)),
            attempt,
            step,
            usage,
        });
    }
    compactions.append_to(&mut snapshot)?;
    dispatch::merge(&mut snapshot, ledger, &history)?;
    refreshes.append_to(&mut snapshot)?;
    requests.attach(&mut snapshot)?;
    snapshot
        .attempts
        .sort_by(|a, b| a.attempt.as_str().cmp(b.attempt.as_str()));
    Ok(snapshot)
}

#[cfg(test)]
mod tests;
