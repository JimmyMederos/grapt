//! Admission for unsettled forms, decided inside the creating transaction
//! against exactly the bounds every listing reads: the per-form creation event,
//! the 128-row page and the 4 MiB aggregate. A form the store accepts can
//! always be listed, so no write can make `pending_forms`, a Session snapshot
//! or a recovery pass refuse afterwards.

use super::FormError;
use crate::form::catalog::{MAX_FORM_CATALOG_BYTES, MAX_FORM_CATALOG_ROWS, MAX_FORM_EVENT_BYTES};
use serde_json::Value;

/// Which listing a new form joins.
#[derive(Debug, Clone, Copy)]
pub(super) enum Listing {
    /// Every unsettled Session form, read together by `pending_forms`.
    Session,
    /// Pending and suspended global forms, read by `pending_global_forms`.
    Global,
}

/// Rows and stored creation-event bytes the listing already holds. Each
/// form's creation event is the byte measure its reader accumulates.
const SESSION_HELD: &str = "SELECT count(*), coalesce(sum(bytes), 0) FROM (
        SELECT (SELECT length(CAST(e.data AS BLOB)) FROM event e
                WHERE e.aggregate_family = 'session' AND e.aggregate_id = f.session_id
                  AND e.type = 'form.created.1'
                  AND CASE WHEN typeof(e.data) = 'text' AND json_valid(e.data)
                           THEN json_extract(e.data, '$.form.id') END = f.id
                ORDER BY e.seq LIMIT 1) AS bytes
        FROM form_request f
        WHERE f.status NOT IN ('answered', 'cancelled') AND f.session_id IS NOT NULL
        LIMIT ?1)";
const GLOBAL_HELD: &str = "SELECT count(*), coalesce(sum(bytes), 0) FROM (
        SELECT (SELECT length(CAST(e.data AS BLOB)) FROM event e
                WHERE e.aggregate_family = 'form' AND e.aggregate_id = f.id
                  AND e.type = 'form.created.2'
                ORDER BY e.seq LIMIT 1) AS bytes
        FROM form_request f
        WHERE f.session_id IS NULL AND f.status IN ('pending', 'suspended')
        LIMIT ?1)";

/// Refuse a creation whose event, row or bytes a later listing would refuse.
pub(super) fn admit(
    connection: &rusqlite::Connection,
    listing: Listing,
    data: &Value,
) -> Result<(), FormError> {
    let bytes = crate::event::canonical_string(data).len();
    // The live event wraps this record in its own envelope under one bound. A
    // global form's record is already kept that much smaller.
    let bound = match listing {
        Listing::Session => MAX_FORM_EVENT_BYTES - 16 * 1024,
        Listing::Global => MAX_FORM_EVENT_BYTES,
    };
    if bytes > bound {
        return Err(FormError::Capacity(
            "the form exceeds its 240 KiB record bound",
        ));
    }
    let sql = match listing {
        Listing::Session => SESSION_HELD,
        Listing::Global => GLOBAL_HELD,
    };
    let (rows, held): (i64, i64) =
        connection.query_row(sql, [MAX_FORM_CATALOG_ROWS as i64], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    if rows >= MAX_FORM_CATALOG_ROWS as i64 {
        return Err(FormError::Capacity("128 forms are already open"));
    }
    let held = usize::try_from(held)
        .map_err(|_| FormError::Capacity("open forms report an invalid byte total"))?;
    if held.saturating_add(bytes) > MAX_FORM_CATALOG_BYTES {
        return Err(FormError::Capacity(
            "open forms would exceed their 4 MiB listing bound",
        ));
    }
    Ok(())
}

/// The global row bound alone, checked before a new global aggregate is
/// elected; creation then checks rows and bytes again in its transaction.
pub(super) fn global_rows(connection: &rusqlite::Connection) -> Result<(), FormError> {
    let pending: i64 = connection.query_row(
        "SELECT COUNT(*) FROM (SELECT 1 FROM form_request WHERE status IN ('pending','suspended') LIMIT 128)",
        [],
        |row| row.get(0),
    )?;
    if pending >= 128 {
        return Err(FormError::Global("pending form bound reached".into()));
    }
    Ok(())
}
