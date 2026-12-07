//! Agent-authored mail shares capture and replay with operation results.

use super::*;

pub(super) fn pending(
    conn: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Vec<Item>, OperationMailError> {
    let mut query = conn.prepare(
        "SELECT e.seq, CASE WHEN length(CAST(e.data AS BLOB))<=397312 THEN e.data END,
            CASE WHEN length(CAST(e.type AS BLOB))<=256 THEN e.type END
         FROM event e WHERE e.aggregate_family='session' AND e.aggregate_id=?1
            AND e.type LIKE 'session.input.admitted.%'
            AND CASE WHEN json_valid(e.data) THEN json_extract(e.data,'$.input.type')='agent-message' ELSE 1 END
            AND NOT EXISTS(SELECT 1 FROM event c WHERE c.id='evt_agent_mail_' || json_extract(e.data,'$.inputID'))
         ORDER BY e.seq LIMIT 8")?;
    let mut rows = query.query([session.as_str()])?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        let seq = u64::try_from(row.get::<_, i64>(0)?)
            .map_err(|_| OperationMailError::Invalid("negative agent message sequence"))?;
        let raw: Option<String> = row.get(1)?;
        let kind: Option<String> = row.get(2)?;
        if kind.as_deref() != Some("session.input.admitted.1") {
            return Err(OperationMailError::Unsupported(
                "agent message has an unknown admission version",
            ));
        }
        let data = serde_json::from_str(&raw.ok_or(OperationMailError::Bound(
            "agent message exceeds its read bound",
        ))?)?;
        items.push(decode_item(session, seq, data)?);
    }
    Ok(items)
}
