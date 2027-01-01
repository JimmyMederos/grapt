//! How large a Session's current instructions are, read under the bounds a
//! request reads them under and without handing out a value.
use super::*;
use rusqlite::Connection;

/// The most one stored fork event may hold, and its id and kind: what the
/// request fold takes of any other row.
const MAX_FORK_BYTES: i64 = 65_536;
const MAX_ID_BYTES: i64 = 256;
const MAX_KIND_BYTES: i64 = 128;
const MAX_FORKS: usize = 128;

impl InstructionService {
    /// Each current instruction's key and the stored bytes of its value, or
    /// `None` before any was captured.
    ///
    /// Rows and bytes are bounded across the whole lineage, and each value's
    /// stored length is charged before it is read. What [`Self::current`]
    /// skips and names is refused here: sizes that leave a damaged event out
    /// would read as the whole.
    pub fn current_sizes(
        store: &EventStore,
        session: &SessionId,
    ) -> Result<Option<Vec<(InstructionKey, u64)>>, InstructionError> {
        let conn = store.connection();
        check_fork_bounds(conn, session)?;
        let fold = history::fold_request_history(conn, session)?;
        if let Some(skipped) = fold.skipped.first() {
            return Err(InstructionError::Corruption {
                reason: format!(
                    "{} instruction events of {} are unreadable, the first because {}",
                    fold.skipped.len(),
                    skipped.session,
                    skipped.reason
                ),
            });
        }
        request_history::validate_request_cache_bounds(conn, session)?;
        check_cache(conn, session, &fold)?;
        let Some(state) = fold.state() else {
            return Ok(None);
        };
        let sized = state.current.iter().map(|(key, hash)| {
            let bytes = history::request_blob_size(conn, *hash)?;
            Ok((key.clone(), u64::try_from(bytes).unwrap_or(u64::MAX)))
        });
        sized.collect::<Result<_, _>>().map(Some)
    }
}

/// Refuse a lineage holding an oversized fork event before the fold walks it.
fn check_fork_bounds(conn: &Connection, session: &SessionId) -> Result<(), InstructionError> {
    let mut head = session.clone();
    for _ in 0..MAX_FORKS {
        let past: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM event
               WHERE aggregate_id = ?1 AND type LIKE 'session.forked.%'
                 AND (length(CAST(data AS BLOB)) > ?2 OR length(CAST(id AS BLOB)) > ?3
                   OR length(CAST(type AS BLOB)) > ?4))",
            (head.as_str(), MAX_FORK_BYTES, MAX_ID_BYTES, MAX_KIND_BYTES),
            |row| row.get(0),
        )?;
        if past {
            return Err(InstructionError::EntryBound {
                bound: "instruction fork event",
            });
        }
        let Some(fork) = history::load_fork(conn, &head)? else {
            return Ok(());
        };
        head = fork.parent().clone();
    }
    // A longer or circular lineage is the fold's own refusal.
    Ok(())
}
