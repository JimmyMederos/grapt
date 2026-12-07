//! Bounded newest-first reads retain the same verified recipient and original rows.
use super::*;

#[derive(Debug)]
pub struct RemoteMailboxRecentPage {
    pub records: Vec<RemoteMailboxRecord>,
    pub next_before: Option<MailboxAdmissionSeq>,
    pub decoded_bytes: usize,
    /// The newest row this page scanned, in any scope: a pass that starts at
    /// the newest row records it as its high-water mark.
    pub top: Option<MailboxAdmissionSeq>,
}

pub(in crate::persistence) fn read_recent_remote_mailbox_for_binding(
    conn: &rusqlite::Connection,
    expected: &RemoteMailboxScope,
    before: Option<MailboxAdmissionSeq>,
    limit: usize,
    max_bytes: usize,
) -> Result<RemoteMailboxRecentPage, WriteError> {
    read_recent_remote_mailbox_for_binding_rows(
        conn,
        expected,
        before,
        limit,
        max_bytes,
        HistoryRows::All,
    )
}

pub(in crate::persistence) fn read_recent_open_remote_mailbox_for_binding(
    conn: &rusqlite::Connection,
    expected: &RemoteMailboxScope,
    before: Option<MailboxAdmissionSeq>,
    limit: usize,
    max_bytes: usize,
) -> Result<RemoteMailboxRecentPage, WriteError> {
    read_recent_remote_mailbox_for_binding_rows(
        conn,
        expected,
        before,
        limit,
        max_bytes,
        HistoryRows::OpenScan,
    )
}

pub(in crate::persistence) fn read_recent_remote_mailbox_for_binding_rows(
    conn: &rusqlite::Connection,
    expected: &RemoteMailboxScope,
    before: Option<MailboxAdmissionSeq>,
    limit: usize,
    max_bytes: usize,
    rows: HistoryRows,
) -> Result<RemoteMailboxRecentPage, WriteError> {
    read_recent_remote_mailbox_above(
        conn,
        expected,
        before,
        MailboxCursor::START,
        limit,
        max_bytes,
        rows,
    )
}

pub(in crate::persistence) fn read_recent_remote_mailbox_above(
    conn: &rusqlite::Connection,
    expected: &RemoteMailboxScope,
    before: Option<MailboxAdmissionSeq>,
    floor: MailboxCursor,
    limit: usize,
    max_bytes: usize,
    rows: HistoryRows,
) -> Result<RemoteMailboxRecentPage, WriteError> {
    if limit == 0 || max_bytes == 0 {
        return Err(refusal("remote page bounds must be positive"));
    }
    let limit = limit.min(MAX_MAILBOX_PAGE_MESSAGES);
    let upper = before
        .map(|seq| {
            i64::try_from(seq.value().saturating_sub(1))
                .map_err(|_| refusal("remote page cursor exceeds SQL bound"))
        })
        .transpose()?
        .unwrap_or(i64::MAX);
    let (sql, check) = rows.select(true);
    let mut statement = conn.prepare_cached(&sql)?;
    let mut found = statement.query(rusqlite::params![
        expected.recipient.as_str(),
        upper,
        i64::try_from(limit + 1).map_err(|_| refusal("remote page count exceeds SQL bound"))?,
        i64::try_from(floor.value()).map_err(|_| refusal("remote page floor exceeds SQL bound"))?
    ])?;
    let mut records = Vec::new();
    let mut scanned = 0;
    let mut decoded_bytes = 0usize;
    let mut last = None;
    let mut top = None;
    let mut more = false;
    while let Some(row) = found.next()? {
        let stored = bounded_row(row)?;
        let (_, seq) = decode_row_checked(&stored, check)?;
        if scanned == limit || decoded_bytes.saturating_add(stored.record_bytes.len()) > max_bytes {
            if scanned == 0 {
                return Err(refusal(
                    "one recent remote row exceeds the current page byte bound",
                ));
            }
            more = true;
            break;
        }
        scanned += 1;
        decoded_bytes += stored.record_bytes.len();
        last = Some(seq);
        top = top.or(Some(seq));
        if stored.record_bytes.starts_with(TAG) {
            let record = read_record_budgeted(conn, &stored, None, check)?;
            if expected.same_recipient_binding(record.scope()) {
                records.push(record);
            }
        }
    }
    Ok(RemoteMailboxRecentPage {
        records,
        next_before: if more { last } else { None },
        decoded_bytes,
        top,
    })
}
