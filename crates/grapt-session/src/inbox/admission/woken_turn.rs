//! Which turns a background result opened, rather than anybody's prompt.
use grapt_types::inbox::{is_result_record, is_wake_input};
use grapt_types::SessionId;

use super::InboxError;

/// Whether a background result opened the turn that took the input promoted at
/// `through`, and no `visible` user input has joined it up to there. A wake
/// always opens a turn. A result's record does when it is the first input
/// since a run last ended; mail and other synthetic inputs never do.
pub(super) fn woken_turn(
    connection: &rusqlite::Connection,
    session: &SessionId,
    through: i64,
    visible: &str,
) -> Result<bool, InboxError> {
    let mut inputs = connection.prepare(&format!(
        "SELECT id, type FROM session_message
         WHERE session_id = ?1 AND type IN ('user', 'synthetic') AND seq <= ?2
           AND seq > COALESCE((SELECT seq FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND seq < ?2
               AND type IN ('session.execution.succeeded.1',
                   'session.execution.failed.1', 'session.execution.interrupted.1')
             ORDER BY seq DESC LIMIT 1), -1)
           AND ({visible})
         ORDER BY seq DESC"
    ))?;
    let mut rows = inputs.query(rusqlite::params![session.as_str(), through])?;
    let mut opened = false;
    while let Some(row) = rows.next()? {
        let (id, kind): (String, String) = (row.get(0)?, row.get(1)?);
        if kind == "user" {
            return Ok(false);
        }
        if is_wake_input(&id) {
            return Ok(true);
        }
        opened = is_result_record(&id);
    }
    Ok(opened)
}
