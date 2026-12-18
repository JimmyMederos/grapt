//! Whether a fork inherited a captured excerpt, proved hop by hop from the
//! durable fork boundaries and the quote only a fork writes.
use super::OperationMailError;
use grapt_store::history_visibility::HistoryVisibility;
use grapt_types::{EventSeq, SessionId};

/// Fork generations an inherited excerpt is followed through to its owner.
const MAX_FORK_DEPTH: usize = 16;

/// Whether `session` descends by forks from `owner` and every cut on the way
/// carried the capture at `seq`: the owner's capture at or before, and
/// visible to, the cut its child forked through; the quote each fork between
/// materialized or copied at or before, and visible to, its own child's cut;
/// and the quote `session` still visibly carries. A quote is known by the
/// marker only a fork writes, never by metadata a caller can supply.
pub(super) fn inherited(
    conn: &rusqlite::Connection,
    session: &SessionId,
    owner: &SessionId,
    seq: u64,
    source: EventSeq,
) -> Result<bool, OperationMailError> {
    // Each fork on the way up, and the parent sequence it inherited through.
    let mut hops: Vec<(SessionId, u64)> = Vec::new();
    let mut current = session.clone();
    loop {
        if hops.len() == MAX_FORK_DEPTH {
            return Ok(false);
        }
        let Some((parent, through)) = fork_of(conn, &current)? else {
            return Ok(false);
        };
        hops.push((current, through));
        if parent == *owner {
            break;
        }
        current = parent;
    }
    let Some((_, through)) = hops.last() else {
        return Ok(false);
    };
    if seq > *through || !HistoryVisibility::read(conn, owner)?.contained_through(seq, *through) {
        return Ok(false);
    }
    let source = i64::try_from(source.value())
        .map_err(|_| OperationMailError::Bound("mail source exceeds SQLite range"))?;
    for pair in hops.windows(2) {
        let [(_, child_through), (fork, _)] = pair else {
            return Ok(false);
        };
        if !quoted(conn, fork, owner, source, Some(*child_through))? {
            return Ok(false);
        }
    }
    quoted(conn, session, owner, source, None)
}

/// The parent `session` was forked from and the parent sequence it inherited
/// through, from its own `session.forked` boundary.
fn fork_of(
    conn: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Option<(SessionId, u64)>, OperationMailError> {
    use rusqlite::OptionalExtension;
    let fork: Option<(Option<String>, i64)> = conn
        .query_row(
            "SELECT CASE WHEN length(json_extract(data,'$.parentID'))<=512
             THEN json_extract(data,'$.parentID') END, json_extract(data,'$.parentSeq')
             FROM event WHERE aggregate_family='session' AND aggregate_id=?1
             AND type='session.forked.2'",
            [session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((Some(parent), through)) = fork else {
        return Ok(None);
    };
    let parent = parent
        .parse()
        .map_err(|_| OperationMailError::Invalid("fork names no parent Session"))?;
    Ok(u64::try_from(through).ok().map(|through| (parent, through)))
}

/// Whether `holder` carries a fork's quote of `owner`'s mail from `source`:
/// admitted and promoted at or before `through` and visible to that cut, or,
/// with no cut, visible now. A message is in the conversation from its
/// promotion: a rewind cuts there, and the admission row before it stands.
fn quoted(
    conn: &rusqlite::Connection,
    holder: &SessionId,
    owner: &SessionId,
    source: i64,
    through: Option<u64>,
) -> Result<bool, OperationMailError> {
    let bound = through.map_or(i64::MAX, |through| {
        i64::try_from(through).unwrap_or(i64::MAX)
    });
    let mut query = conn.prepare(
        "SELECT promoted.seq FROM event AS admitted JOIN event AS promoted
         ON promoted.aggregate_family='session' AND promoted.aggregate_id=admitted.aggregate_id
         AND promoted.type='session.input.promoted.1'
         AND json_extract(promoted.data,'$.inputID')=json_extract(admitted.data,'$.inputID')
         WHERE admitted.aggregate_family='session' AND admitted.aggregate_id=?1
         AND admitted.type='session.input.admitted.1'
         AND json_extract(admitted.data,'$.input.type')='synthetic'
         AND json_extract(admitted.data,'$.input.forkMail.parentID')=?2
         AND json_extract(admitted.data,'$.input.forkMail.sourceSeq')=?3
         AND admitted.seq<=?4 AND promoted.seq<=?4 LIMIT 8",
    )?;
    let promoted = query
        .query_map((holder.as_str(), owner.as_str(), source, bound), |row| {
            row.get::<_, i64>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let visible = HistoryVisibility::read(conn, holder)?;
    Ok(promoted
        .into_iter()
        .filter_map(|seq| u64::try_from(seq).ok())
        .any(|seq| match through {
            Some(through) => visible.contained_through(seq, through),
            None => visible.contains(seq),
        }))
}
