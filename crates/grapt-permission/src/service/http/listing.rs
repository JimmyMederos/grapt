//! The open requests, read from the store alone. Listing needs no approval
//! state, so a pinned read (a session snapshot's lease) lists them without
//! the writer-owned lock that guards approvals.

use super::*;

/// Open requests read per page by the startup recovery pass.
const RECOVERY_PAGE: i64 = 64;

/// One open request as stored: projection row, request and session.
pub(super) type OpenRequestRow = (i64, Option<String>, Option<String>);

/// The next page of open requests of every owner after projection row
/// `after`, as stored: row, request and session. A store without the
/// permission projection has none.
pub(super) fn open_requests_after(
    store: &EventStore,
    after: i64,
) -> Result<Vec<OpenRequestRow>, PermissionHttpError> {
    let projected: bool = store.connection().query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'permission_request')",
        [],
        |row| row.get(0),
    )?;
    if !projected {
        return Ok(Vec::new());
    }
    let mut statement = store.connection().prepare(
        "SELECT rowid, id, session_id FROM permission_request
         WHERE rowid > ?1 AND status IN ('open', 'pending', 'suspended')
         ORDER BY rowid LIMIT ?2",
    )?;
    let rows = statement.query_map(rusqlite::params![after, RECOVERY_PAGE], |row| {
        // Preserve the rowid even for blobs or invalid UTF-8. The caller
        // reports the skipped row and advances past it with this page.
        let text = |index: usize| -> rusqlite::Result<Option<String>> {
            Ok(row.get_ref(index)?.as_str().ok().map(str::to_owned))
        };
        Ok((row.get(0)?, text(1)?, text(2)?))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

impl PermissionHttpState {
    /// The open requests, read from the store alone: no approval state, so a
    /// pinned read (a snapshot's lease) needs no writer-owned lock to list them.
    pub fn list_from(
        store: &EventStore,
        owner: &PermissionOwner<'_>,
        session: Option<&SessionId>,
    ) -> Result<PermissionHttpPage, PermissionHttpError> {
        let mut statement = store.connection().prepare(
            "SELECT p.id, p.session_id, p.action, p.status, p.suspended_reason,
                    h.agent_id, h.resources_json, h.save_json, h.metadata_json, h.source_json
             FROM permission_request p JOIN permission_http_request h ON h.id = p.id
             WHERE h.owner_subject = ?1 AND h.owner_client = ?2
               AND (?3 IS NULL OR p.session_id = ?3)
               AND p.status IN ('pending', 'suspended')
             ORDER BY p.rowid DESC LIMIT ?4",
        )?;
        let rows = statement.query_map(
            rusqlite::params![
                owner.subject,
                owner.client.as_str(),
                session.map(SessionId::as_str),
                i64::try_from(MAX_HTTP_PERMISSION_ROWS + 1).map_err(|_| {
                    PermissionHttpError::ApprovalBound {
                        max: MAX_HTTP_PERMISSION_ROWS,
                    }
                })?
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            },
        )?;
        let mut requests = rows
            .map(|row| decode_row(row.map_err(PermissionError::Sqlite)?))
            .collect::<Result<Vec<_>, _>>()?;
        let has_more = requests.len() > MAX_HTTP_PERMISSION_ROWS;
        requests.truncate(MAX_HTTP_PERMISSION_ROWS);
        Ok(PermissionHttpPage { requests, has_more })
    }
}
