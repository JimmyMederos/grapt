//! What decides whether a record left for a Session may start a turn of it.

use super::*;

/// `?2` is the record and `?3` the event of its one wake. A prompt not taken
/// yet, or taken but not running yet, is somebody's turn: it must not be
/// joined by a wake that carries an earlier turn's limits.
const STANDING: &str = "WITH last_run AS (SELECT seq, type FROM event
         WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND type IN ('session.execution.started.1', 'session.execution.succeeded.1',
               'session.execution.failed.1', 'session.execution.interrupted.1')
         ORDER BY seq DESC LIMIT 1)
     SELECT EXISTS(SELECT 1 FROM session_pending WHERE session_id = ?1 AND id = ?2),
       EXISTS(SELECT 1 FROM event WHERE id = ?3),
       EXISTS(SELECT 1 FROM session_pending WHERE session_id = ?1 AND input_type = 'user'),
       EXISTS(SELECT 1 FROM session_message WHERE session_id = ?1 AND type = 'user'
             AND seq > COALESCE((SELECT seq FROM last_run), 0)),
       (SELECT type FROM last_run)";

/// What a record's one wake is decided on.
pub(super) struct Standing {
    /// No turn was given the record.
    pub(super) unread: bool,
    /// A wake was admitted for it, whatever its turn became.
    pub(super) woken: bool,
    /// A user's prompt waits to be taken.
    pub(super) queued: bool,
    /// A prompt was taken after the last run started or ended.
    pub(super) taken: bool,
    pub(super) last_run: Option<String>,
}

impl Standing {
    pub(super) fn read(
        connection: &rusqlite::Connection,
        session: &SessionId,
        record: &MessageId,
        wake: &EventId,
    ) -> Result<Self, InboxError> {
        Ok(connection.query_row(
            STANDING,
            rusqlite::params![session.as_str(), record.as_str(), wake.as_str()],
            |row| {
                Ok(Self {
                    unread: row.get(0)?,
                    woken: row.get(1)?,
                    queued: row.get(2)?,
                    taken: row.get(3)?,
                    last_run: row.get(4)?,
                })
            },
        )?)
    }

    /// A prompt was taken, but its run has not started.
    pub(super) fn starting(&self) -> bool {
        self.taken && self.last_run.as_deref() != Some("session.execution.started.1")
    }
}
