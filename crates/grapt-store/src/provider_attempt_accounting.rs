//! Permanent send-permit evidence, independent of reclaimable recovery receipts.
use crate::attempt_receipt::{decode_record, AttemptReceiptRecord, AttemptRecordCeiling};
use crate::read_snapshot::ReadSnapshot;
use grapt_types::SessionId;

#[cfg(test)]
mod tests;

/// The accounting table as this store declares it. A read snapshot may not run
/// a pragma, so the declaration says whether attempts can carry the mark.
const DECLARATION: &str =
    "SELECT sql FROM sqlite_master WHERE type='table' AND name='provider_attempt_accounting'";

fn marks_unbilled(declaration: &str) -> bool {
    declaration.contains("unbilled")
}

pub(in crate::persistence) fn ensure_schema(
    tx: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    let installed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_attempt_coverage')",
        [], |row| row.get(0),
    )?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS provider_attempt_accounting (
            attempt_id TEXT PRIMARY KEY NOT NULL, session_id TEXT NOT NULL, record_bytes BLOB NOT NULL,
            unbilled INTEGER NOT NULL DEFAULT 0 CHECK(unbilled IN (0,1))
         );
         CREATE TABLE IF NOT EXISTS provider_attempt_coverage (
            session_id TEXT PRIMARY KEY NOT NULL, complete INTEGER NOT NULL CHECK(complete IN (0,1))
         );",
    )?;
    // Attempts recorded before the mark existed keep an unknown spend.
    let declaration: String = tx.query_row(DECLARATION, [], |row| row.get(0))?;
    if !marks_unbilled(&declaration) {
        tx.execute_batch(
            "ALTER TABLE provider_attempt_accounting
             ADD COLUMN unbilled INTEGER NOT NULL DEFAULT 0 CHECK(unbilled IN (0,1));",
        )?;
    }
    // An upgrade cannot recover already reclaimed identities. Record that gap
    // once, atomically with installation; reopening must never clear it.
    if !installed {
        tx.execute_batch(
            "INSERT INTO provider_attempt_coverage(session_id, complete)
             SELECT aggregate_id, 0 FROM event WHERE aggregate_family='session'
             UNION SELECT session_id, 0 FROM attempt_receipt
             UNION SELECT session_id, 0 FROM attempt_receipt_quarantine;",
        )?;
    }
    Ok(())
}

pub(in crate::persistence) fn ensure_index(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch("CREATE INDEX IF NOT EXISTS provider_attempt_accounting_session_idx ON provider_attempt_accounting(session_id, attempt_id);")
}

use rusqlite::OptionalExtension;

/// Bounded evidence from the same read transaction as the Session facts.
#[derive(Debug)]
pub struct ProviderAttemptAccounting {
    pub coverage_complete: bool,
    pub bytes_read: usize,
    pub attempts: Vec<AccountedAttempt>,
}

/// One permitted attempt.
#[derive(Debug)]
pub struct AccountedAttempt {
    pub record: AttemptReceiptRecord,
    /// The provider refused it before its model ran. `false` is unknown, not
    /// proof of a charge.
    pub unbilled: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum AttemptAccountingError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Snapshot(#[from] crate::read_snapshot::ReadSnapshotError),
    #[error("{0}")]
    AttemptLimitRange(#[from] std::num::TryFromIntError),
    #[error("{0}")]
    Receipt(#[from] crate::attempt_receipt::AttemptReceiptDecodeError),
    #[error("invalid provider attempt coverage")]
    InvalidCoverage,
    #[error("provider attempt limit overflow")]
    AttemptLimitOverflow,
    #[error("provider attempt accounting exceeds attempt bound")]
    AttemptBound,
    #[error("provider attempt identity exceeds byte bound")]
    IdentityBound,
    #[error("provider attempt record exceeds byte bound")]
    RecordBound,
    #[error("accounting byte overflow")]
    ByteOverflow,
    #[error("provider attempt accounting exceeds 64 MiB")]
    PageByteBound,
    #[error("provider attempt record disagrees with its send-permit identity")]
    InconsistentRecord,
}

impl From<AttemptAccountingError> for String {
    fn from(error: AttemptAccountingError) -> Self {
        error.to_string()
    }
}

pub fn read(
    source: &ReadSnapshot<'_>,
    session: &SessionId,
    ceiling: AttemptRecordCeiling,
    max_attempts: usize,
) -> Result<ProviderAttemptAccounting, AttemptAccountingError> {
    let installed: bool = source.prepare_read(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_attempt_coverage')"
    )?.query_row([], |row| row.get(0))?;
    let receipt_table: bool = source.prepare_read(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='attempt_receipt')"
    )?.query_row([], |row| row.get(0))?;
    if !installed && !receipt_table {
        return Ok(ProviderAttemptAccounting {
            coverage_complete: false,
            bytes_read: 0,
            attempts: Vec::new(),
        });
    }
    let coverage: Option<i64> = if installed {
        source
            .prepare_read("SELECT complete FROM provider_attempt_coverage WHERE session_id=?1")?
            .query_row([session.as_str()], |row| row.get(0))
            .optional()?
    } else {
        None
    };
    if coverage.is_some_and(|value| value != 0 && value != 1) {
        return Err(AttemptAccountingError::InvalidCoverage);
    }
    let declaration: Option<String> = source
        .prepare_read(DECLARATION)?
        .query_row([], |row| row.get(0))
        .optional()?;
    let unbilled = if declaration.as_deref().is_some_and(marks_unbilled) {
        "unbilled"
    } else {
        "0"
    };
    // Read each indexed source independently: a UNION sorted with its blobs
    // can materialize the entire Session before the row/byte limits are checked.
    let queries = if installed {
        vec![
            format!("SELECT CASE WHEN length(CAST(attempt_id AS BLOB))<=128 THEN attempt_id END,
                    CASE WHEN length(record_bytes)<=?2 THEN record_bytes END, {unbilled}
             FROM provider_attempt_accounting WHERE session_id=?1 ORDER BY attempt_id LIMIT ?3"),
            "SELECT CASE WHEN length(CAST(attempt_id AS BLOB))<=128 THEN attempt_id END,
                    CASE WHEN length(record_bytes)<=?2 THEN record_bytes END, 0
             FROM attempt_receipt WHERE session_id=?1 AND request_sent_ms IS NOT NULL
               AND NOT EXISTS(SELECT 1 FROM provider_attempt_accounting a WHERE a.attempt_id=attempt_receipt.attempt_id)
             ORDER BY attempt_id LIMIT ?3".to_owned(),
        ]
    } else {
        vec!["SELECT CASE WHEN length(CAST(attempt_id AS BLOB))<=128 THEN attempt_id END,
                     CASE WHEN length(record_bytes)<=?2 THEN record_bytes END, 0
              FROM attempt_receipt WHERE session_id=?1 AND request_sent_ms IS NOT NULL ORDER BY attempt_id LIMIT ?3".to_owned()]
    };
    let limit = i64::try_from(max_attempts)?
        .checked_add(1)
        .ok_or(AttemptAccountingError::AttemptLimitOverflow)?;
    let mut attempts = Vec::new();
    let mut bytes_read = 0_usize;
    for query in queries {
        let mut statement = source.prepare_read(&query)?;
        let mut rows =
            statement.query(rusqlite::params![session.as_str(), ceiling.get(), limit])?;
        while let Some(row) = rows.next()? {
            if attempts.len() == max_attempts {
                return Err(AttemptAccountingError::AttemptBound);
            }
            let id: Option<String> = row.get(0)?;
            let id = id.ok_or(AttemptAccountingError::IdentityBound)?;
            let bytes: Option<Vec<u8>> = row.get(1)?;
            let bytes = bytes.ok_or(AttemptAccountingError::RecordBound)?;
            bytes_read = bytes_read
                .checked_add(bytes.len())
                .ok_or(AttemptAccountingError::ByteOverflow)?;
            if bytes_read > 64 * 1024 * 1024 {
                return Err(AttemptAccountingError::PageByteBound);
            }
            let record = decode_record(&bytes, ceiling)?;
            if record.receipt().attempt().as_str() != id
                || record.receipt().session().as_str() != session.as_str()
                || record.receipt().request_sent_at().is_none()
                || record
                    .receipt()
                    .request_sent_at()
                    .is_some_and(|sent| sent < record.receipt().reserved_at())
            {
                return Err(AttemptAccountingError::InconsistentRecord);
            }
            attempts.push(AccountedAttempt {
                record,
                unbilled: row.get(2)?,
            });
        }
    }
    Ok(ProviderAttemptAccounting {
        coverage_complete: coverage == Some(1),
        bytes_read,
        attempts,
    })
}
