//! Bounded accounting view owned by Session history, not by a product SQL copy.
use super::fold::MessageHistory;
use super::store::SessionHistoryStore;
use grapt_types::SessionId;

use super::accounting_model::ROW_BYTES;
pub use super::accounting_model::{
    AccountingAttempt, AccountingOperation, AccountingRequest, AccountingSnapshot,
    MAX_ACCOUNTING_ATTEMPTS, MAX_ACCOUNTING_BYTES, MAX_ACCOUNTING_ROWS,
};
mod compaction;
mod dispatch;
mod inherited;
mod request_cache;
mod scan;
use scan::Scan;

const PAGE_ROWS: usize = 1024;

impl SessionHistoryStore<'_> {
    /// The store-owned capability holds one read transaction across all keyset pages.
    /// No cursor escapes its snapshot; an interrupted read restarts from scratch.
    pub fn accounting_snapshot(
        source: &grapt_store::read_snapshot::ReadSnapshot<'_>,
        session: &SessionId,
    ) -> Result<AccountingSnapshot, String> {
        if session.as_str().len() > 128 {
            return Err("accounting session identity exceeds 128 bytes".into());
        }
        let ledger = grapt_store::provider_attempt_accounting::read(
            source,
            session,
            grapt_store::AttemptRecordCeiling::new(
                std::num::NonZeroU32::new(65536).ok_or("accounting record bound")?,
            ),
            MAX_ACCOUNTING_ATTEMPTS,
        )?;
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
            let mut statement = source
                .prepare(query)
                .map_err(|e| format!("accounting snapshot query failed: {e}"))?;
            let mut rows = statement
                .query(rusqlite::params![
                    session.as_str(),
                    scan.after,
                    PAGE_ROWS as i64,
                    ROW_BYTES as i64
                ])
                .map_err(|e| format!("accounting snapshot read failed: {e}"))?;
            let mut page_rows = 0;
            while let Some(row) = rows
                .next()
                .map_err(|e| format!("accounting row read failed: {e}"))?
            {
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
) -> Result<AccountingSnapshot, String> {
    let Scan {
        history,
        blocks,
        compactions,
        requests,
        mut snapshot,
        ..
    } = scan;
    if snapshot.events_read == 0 {
        return Err("accounting Session has no durable events".into());
    }
    let inherited = inherited::identities(parent, &history)?;
    if ledger
        .attempts
        .iter()
        .any(|record| inherited.contains(record.receipt().attempt()))
    {
        return Err("child dispatch reuses an inherited Physical Attempt".into());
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
        let usage = grapt_types::usage::reconcile_recorded_usage(history.usage_for(&attempt))
            .map_err(|e| e.to_string())?;
        snapshot.attempts.push(AccountingAttempt {
            terminal_observed: step.is_some_and(|s| history.step_terminal(s).is_some()),
            operation: AccountingOperation::Assistant,
            send_permitted: false,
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
    requests.attach(&mut snapshot)?;
    snapshot
        .attempts
        .sort_by(|a, b| a.attempt.as_str().cmp(b.attempt.as_str()));
    Ok(snapshot)
}

#[cfg(test)]
mod tests;
