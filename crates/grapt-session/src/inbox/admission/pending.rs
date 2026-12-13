//! Read pending user inputs through the owning projection and exact admission event.
//! A pending compaction is not an input; [`Inbox::pending_compaction`] reads it.
use super::*;

const MAX_PENDING_ROWS: u32 = 128;
const MAX_PENDING_ID_BYTES: i64 = 512;
const MAX_PROMOTION_TEXT_BYTES: i64 = 8 * 1024 * 1024;
const MAX_PROMOTION_BYTES: usize = 32 * 1024 * 1024;
/// The synthetic admission ceilings, which every pending read shares.
pub(super) const MAX_DESCRIPTION_BYTES: i64 = 4 * 1024;
pub(super) const MAX_METADATA_BYTES: i64 = 64 * 1024;

pub(super) fn check_admission_capacity(
    tx: &Transaction<'_>,
    session: &SessionId,
    input: &MessageId,
    text: &str,
) -> Result<(), InboxError> {
    if input.as_str().len() > MAX_PENDING_ID_BYTES as usize {
        return Err(InboxError::PendingBound("pending input id bytes"));
    }
    if text.len() > MAX_PROMOTION_TEXT_BYTES as usize {
        return Err(InboxError::PendingBound("pending input text bytes"));
    }
    let (rows, bytes): (u32, i64) = tx.query_row(
        "SELECT count(*), coalesce(sum(bytes), 0) FROM (
             SELECT length(CAST(text AS BLOB)) + length(CAST(id AS BLOB)) AS bytes
             FROM session_pending WHERE session_id = ?1 AND input_type != 'compaction'
             LIMIT ?2
         )",
        rusqlite::params![session.as_str(), MAX_PENDING_ROWS],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if rows >= MAX_PENDING_ROWS {
        return Err(InboxError::PendingBound("128 rows"));
    }
    let bytes = usize::try_from(bytes)
        .map_err(|_| InboxError::PendingBound("pending response byte bound"))?;
    if bytes.saturating_add(text.len() + input.as_str().len()) > MAX_PROMOTION_BYTES {
        return Err(InboxError::PendingBound("pending response byte bound"));
    }
    Ok(())
}

pub(super) fn admission_write_error(error: WriteError) -> InboxError {
    match error {
        WriteError::Decode(reason) if reason.is_oversized_data() => {
            InboxError::PendingBound("encoded admission bytes")
        }
        other => other.into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInput {
    pub input: MessageId,
    pub kind: PromotedInputKind,
    pub text: String,
    pub description: Option<String>,
    pub metadata: Option<Value>,
    pub delivery: DeliveryMode,
    pub seq: u64,
    pub created_ms: i64,
}

impl Inbox {
    /// The complete pending inventory, read under exactly the bounds
    /// [`check_admission_capacity`] admits: every listing, followup claim and
    /// promotion sees what admission accepted, so no admitted input can make a
    /// later read refuse. Exceeding a bound refuses rather than truncates.
    pub fn pending_inputs_within(
        conn: &rusqlite::Connection,
        session: &SessionId,
    ) -> Result<Vec<PendingInput>, InboxError> {
        Self::pending_inputs_bounded_within(conn, session, None)
    }

    /// Corroborate one pending input without reading the rest of the queue.
    pub fn pending_input_within(
        conn: &rusqlite::Connection,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<Option<PendingInput>, InboxError> {
        Ok(Self::pending_inputs_bounded_within(conn, session, Some(input))?.pop())
    }

    fn pending_inputs_bounded_within(
        conn: &rusqlite::Connection,
        session: &SessionId,
        input: Option<&MessageId>,
    ) -> Result<Vec<PendingInput>, InboxError> {
        // Each column is withheld past its bound before it is allocated, and
        // a withheld column refuses by name: never an absent value, never a
        // driver type error.
        let mut query = conn.prepare(
            "SELECT CASE WHEN length(CAST(id AS BLOB)) <= ?4 THEN id END,
                    CASE WHEN length(CAST(text AS BLOB)) <= ?2 THEN text END,
                    CASE WHEN length(CAST(delivery AS BLOB)) <= 16 THEN delivery END,
                    admitted_seq,
                    CASE WHEN length(CAST(input_type AS BLOB)) <= 16 THEN input_type END,
                    description IS NOT NULL,
                    CASE WHEN length(CAST(description AS BLOB)) <= ?6 THEN description END,
                    metadata_json IS NOT NULL,
                    CASE WHEN length(CAST(metadata_json AS BLOB)) <= ?7 THEN metadata_json END
             FROM session_pending WHERE session_id = ?1 AND input_type != 'compaction'
                AND (?5 IS NULL OR id = ?5)
             ORDER BY admitted_seq, id LIMIT ?3",
        )?;
        let mut rows = query.query(rusqlite::params![
            session.as_str(),
            MAX_PROMOTION_TEXT_BYTES,
            MAX_PENDING_ROWS + 1,
            MAX_PENDING_ID_BYTES,
            input.map(MessageId::as_str),
            MAX_DESCRIPTION_BYTES,
            MAX_METADATA_BYTES,
        ])?;
        let bounded = |value: Option<String>, bound: &'static str| {
            value.ok_or(InboxError::PendingBound(bound))
        };
        let optional =
            |present: bool, value: Option<String>, bound: &'static str| match (present, value) {
                (false, _) => Ok(None),
                (true, Some(value)) => Ok(Some(value)),
                (true, None) => Err(InboxError::PendingBound(bound)),
            };
        let mut result = Vec::new();
        let mut bytes = 0usize;
        while let Some(row) = rows.next()? {
            if result.len() == MAX_PENDING_ROWS as usize {
                return Err(InboxError::PendingBound("128 rows"));
            }
            let input: MessageId = bounded(row.get(0)?, "pending input id bytes")?
                .parse()
                .map_err(|_| InboxError::PendingBound("invalid input id"))?;
            let text = bounded(row.get(1)?, "pending input text bytes")?;
            let delivery = delivery_from_str(&bounded(row.get(2)?, "invalid delivery")?)
                .ok_or(InboxError::PendingBound("invalid delivery"))?;
            let stored_seq: i64 = row.get(3)?;
            let kind = PromotedInputKind::from_str(&bounded(row.get(4)?, "invalid input type")?)
                .ok_or(InboxError::PendingBound("invalid input type"))?;
            let description = optional(row.get(5)?, row.get(6)?, "pending description bytes")?;
            let metadata = optional(row.get(7)?, row.get(8)?, "pending metadata bytes")?
                .map(|raw| serde_json::from_str(&raw))
                .transpose()
                .map_err(|_| InboxError::PendingBound("invalid metadata"))?;
            let seq = u64::try_from(stored_seq)
                .map_err(|_| InboxError::PendingBound("negative admission sequence"))?;
            bytes += text.len() + input.as_str().len();
            if bytes > MAX_PROMOTION_BYTES {
                return Err(InboxError::PendingBound("pending response byte bound"));
            }
            // Sequence is the primary key: decode exactly the owner's event, with
            // a bounded allocation before inspecting its untrusted JSON.
            let (created_ms, raw_event): (i64, Option<String>) = conn.query_row(
                "SELECT created, CASE WHEN length(CAST(data AS BLOB)) <= ?3 THEN data END
                 FROM event WHERE seq = ?1 AND aggregate_family = 'session'
                   AND aggregate_id = ?2 AND type = 'session.input.admitted.1'",
                rusqlite::params![stored_seq, session.as_str(), MAX_ADMISSION_EVENT_BYTES],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let raw_event = bounded(raw_event, "encoded admission bytes")?;
            if created_ms < 0 {
                return Err(InboxError::PendingBound("negative admission time"));
            }
            let pending = PendingInput {
                input,
                kind,
                text,
                description,
                metadata,
                delivery,
                seq,
                created_ms,
            };
            corroborate_pending(&pending, session, &raw_event)?;
            result.push(pending);
        }
        Ok(result)
    }
}

impl<S: InboxStore> Inbox<S> {
    /// A complete bounded inventory; exceeding a bound refuses rather than truncates.
    pub fn pending_inputs(&self, session: &SessionId) -> Result<Vec<PendingInput>, InboxError> {
        Inbox::pending_inputs_within(self.store.connection(), session)
    }
}

fn corroborate_pending(
    pending: &PendingInput,
    session: &SessionId,
    raw_event: &str,
) -> Result<(), InboxError> {
    let data: Value = serde_json::from_str(raw_event).map_err(|error| InboxError::Corruption {
        input: pending.input.clone(),
        reason: error.to_string(),
    })?;
    let event = InboxEvent::decode("session.input.admitted", 1, &data).map_err(|error| {
        InboxError::Corruption {
            input: pending.input.clone(),
            reason: error.to_string(),
        }
    })?;
    let expected = match pending.kind {
        PromotedInputKind::User => InboxEvent::Admitted {
            session: session.clone(),
            input: pending.input.clone(),
            delivery: pending.delivery,
        },
        PromotedInputKind::Synthetic => InboxEvent::SyntheticAdmitted {
            session: session.clone(),
            input: pending.input.clone(),
            delivery: pending.delivery,
        },
    };
    if event != Some(expected)
        || data.pointer("/input/data/text").and_then(Value::as_str) != Some(pending.text.as_str())
        || data
            .pointer("/input/data/description")
            .and_then(Value::as_str)
            != pending.description.as_deref()
        || data.pointer("/input/data/metadata") != pending.metadata.as_ref()
    {
        return Err(InboxError::Corruption {
            input: pending.input.clone(),
            reason: "pending projection disagrees with its admission".to_owned(),
        });
    }
    Ok(())
}
