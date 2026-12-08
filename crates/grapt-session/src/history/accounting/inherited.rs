//! Exclude copied context only when the frozen parent proves its usage.
use super::scan::check_attempt_bound;
use super::AccountingError;
use crate::history::accounting_model::{
    AccountingSnapshot, MAX_ACCOUNTING_BYTES, MAX_ACCOUNTING_ROWS, ROW_BYTES,
};
use crate::history::fold::MessageHistory;
use crate::history::kinds::classify_row;
use crate::history::model::HistoryRow;
use grapt_types::{PhysicalAttemptId, SessionId};
use std::collections::HashSet;

pub(super) fn read(
    source: &grapt_store::read_snapshot::ReadSnapshot<'_>,
    session: &SessionId,
    snapshot: &mut AccountingSnapshot,
) -> Result<MessageHistory, AccountingError> {
    let mut statement = source.prepare(crate::fork_boundary::SQL)?;
    let mut boundary_statement = source.prepare(crate::fork_boundary::BOUNDARY_SQL)?;
    let Some(boundary) =
        crate::fork_boundary::read(&mut statement, &mut boundary_statement, session)?
    else {
        return Ok(MessageHistory::default());
    };
    let mut parent = MessageHistory::default();
    if boundary.parent_seq() == grapt_types::ParentSeq::Nothing {
        return Ok(parent);
    }
    let mut statement = source.prepare(
        "SELECT seq, CASE WHEN length(CAST(type AS BLOB)) <= 128 THEN type END,
             CASE WHEN length(CAST(data AS BLOB)) <= ?3 THEN data END
         FROM event WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND seq <= ?2 ORDER BY seq LIMIT ?4",
    )?;
    let mut rows = statement.query(rusqlite::params![
        boundary.parent().as_str(),
        boundary.parent_seq().as_raw(),
        ROW_BYTES as i64,
        (MAX_ACCOUNTING_ROWS + 1) as i64
    ])?;
    while let Some(row) = rows.next()? {
        if snapshot.events_read == MAX_ACCOUNTING_ROWS {
            return Err(AccountingError::Bound(
                "accounting inherited row bound exceeded",
            ));
        }
        let seq: i64 = row.get(0)?;
        let kind: Option<String> = row.get(1)?;
        let data: Option<String> = row.get(2)?;
        let kind = kind.ok_or(AccountingError::Bound(
            "inherited accounting kind exceeds its bound",
        ))?;
        let data = data.ok_or(AccountingError::Bound(
            "inherited accounting data exceeds its bound",
        ))?;
        snapshot.events_read += 1;
        snapshot.bytes_read = snapshot
            .bytes_read
            .checked_add(kind.len() + data.len())
            .ok_or(AccountingError::Bound("accounting input byte overflow"))?;
        if snapshot.bytes_read > MAX_ACCOUNTING_BYTES {
            return Err(AccountingError::Bound("accounting input exceeds 64 MiB"));
        }
        let Some(row) = classify_row(&kind, seq, &data)
            .map_err(|(kind, source)| super::row_source(seq, &kind, source))?
        else {
            continue;
        };
        parent.apply(HistoryRow {
            seq: row.seq,
            kind_name: row.name,
            kind_version: row.version,
            data: &row.value,
        })?;
        check_attempt_bound(&parent, 0)?;
        if parent.usage_attempts().any(|(_, values)| values.len() > 64) {
            return Err(AccountingError::Bound(
                "inherited attempt exceeds 64 usage observations",
            ));
        }
    }
    Ok(parent)
}

pub(super) fn identities(
    parent: &MessageHistory,
    child: &MessageHistory,
) -> Result<HashSet<PhysicalAttemptId>, AccountingError> {
    let inherited: HashSet<_> = parent.attempts().cloned().collect();
    for (attempt, observations) in child.usage_attempts() {
        if !inherited.contains(attempt) {
            continue;
        }
        let frozen = parent.usage_for(attempt);
        if observations.iter().any(|usage| !frozen.contains(usage)) {
            return Err(AccountingError::Conflict(
                "copied usage differs from frozen parent evidence",
            ));
        }
    }
    Ok(inherited)
}
