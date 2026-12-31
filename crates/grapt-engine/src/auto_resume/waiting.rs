//! What a Session's turn waits for its user to settle: such a turn is not
//! resumed over the user's head.
use super::store::table_exists;
use super::ResumeError;
use grapt_types::SessionId;
use std::collections::HashSet;

/// Sessions with a pending form or an open permission request: startup
/// recovery settles both, so each must be fenced before it does, or the
/// settlement would read as a session nothing was waiting on. A question its
/// turn did not wait for stays open and fences nothing.
pub(super) fn collect_pre_recovery_form_sessions(
    conn: &rusqlite::Connection,
) -> Result<HashSet<SessionId>, ResumeError> {
    let forms = table_exists(conn, "form_request")?;
    let permissions = table_exists(conn, "permission_request")?;
    let query = match (forms, permissions) {
        (false, false) => return Ok(HashSet::new()),
        (true, false) => pending_form_sessions(),
        (false, true) => OPEN_PERMISSION_SESSIONS.to_owned(),
        (true, true) => format!(
            "{} UNION {OPEN_PERMISSION_SESSIONS}",
            pending_form_sessions()
        ),
    };
    let mut stmt = conn
        .prepare(&query)
        .map_err(ResumeError::PreRecoveryFormScanPrepare)?;
    let mut rows = stmt.query([]).map_err(ResumeError::PreRecoveryFormScan)?;
    let mut sessions = HashSet::new();
    while let Some(row) = rows.next().map_err(ResumeError::PreRecoveryFormRow)? {
        let permission: bool = row.get(1).map_err(ResumeError::PreRecoveryFormRow)?;
        // Cancellation reports malformed rows by rowid. Fence any valid
        // session even when its request id cannot be decoded. Forms keep
        // their existing strict decoding.
        let raw = row.get::<_, String>(0);
        if permission {
            if let Some(session) = raw.ok().and_then(|id| id.parse().ok()) {
                sessions.insert(session);
            }
            continue;
        }
        let session = raw
            .map_err(ResumeError::PreRecoveryFormRow)?
            .parse()
            .map_err(ResumeError::PreRecoveryFormSessionId)?;
        sessions.insert(session);
    }
    Ok(sessions)
}

fn pending_form_sessions() -> String {
    format!(
        "SELECT f.session_id, 0 FROM form_request f
         WHERE f.status = 'pending' AND f.session_id IS NOT NULL AND {}",
        grapt_store::form::service::waited_for_sql()
    )
}

const OPEN_PERMISSION_SESSIONS: &str = "SELECT session_id, 1 FROM permission_request
     WHERE status IN ('open', 'pending', 'suspended') AND session_id IS NOT NULL";

/// Fail-closed check for open/suspended permissions or pending forms a turn
/// waits for.
pub(super) fn has_pending_approval_or_form(
    conn: &rusqlite::Connection,
    session: &SessionId,
) -> Result<bool, ResumeError> {
    if table_exists(conn, "permission_request")? {
        let open_permissions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM permission_request
                 WHERE session_id = ?1 AND status IN ('open', 'pending', 'suspended')",
                [session.as_str()],
                |row| row.get(0),
            )
            .map_err(ResumeError::PermissionRequestLookup)?;
        if open_permissions > 0 {
            return Ok(true);
        }
    }
    if table_exists(conn, "form_request")? {
        let open_forms: i64 = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM form_request f
                     WHERE f.session_id = ?1 AND f.status = 'pending' AND {}",
                    grapt_store::form::service::waited_for_sql()
                ),
                [session.as_str()],
                |row| row.get(0),
            )
            .map_err(ResumeError::FormRequestLookup)?;
        if open_forms > 0 {
            return Ok(true);
        }
    }
    Ok(false)
}
