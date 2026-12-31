//! Which turns a background result opened, rather than anybody's prompt.
use grapt_types::inbox::{is_result_record, is_wake_input};
use grapt_types::{MessageId, SessionId};

use super::InboxError;

/// The background result that opened the turn which took the input promoted at
/// `through`, unless a `visible` user input has joined it up to there. A
/// result's record opens the turn when it is the first input since a run last
/// ended, and a wake when no such record came before it. Whatever comes later
/// joins the turn: its opener never changes. Mail and other synthetic inputs
/// open none.
pub(super) fn turn_opener(
    connection: &rusqlite::Connection,
    session: &SessionId,
    through: i64,
    visible: &str,
) -> Result<Option<MessageId>, InboxError> {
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
    let (mut wake, mut first) = (None, None);
    while let Some(row) = rows.next()? {
        let (id, kind): (String, String) = (row.get(0)?, row.get(1)?);
        if kind == "user" {
            // Its turn reads whatever came after it.
            return Ok(None);
        }
        if is_wake_input(&id) {
            wake = Some(id.clone());
        }
        first = Some(id);
    }
    let opener = first.filter(|id| is_result_record(id)).or(wake);
    opener
        .map(|id| id.parse())
        .transpose()
        .map_err(|_| InboxError::PendingBound("invalid input id"))
}
