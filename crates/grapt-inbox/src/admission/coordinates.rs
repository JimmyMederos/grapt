//! Bounded read-only admission coordinates through the Inbox owner.
use super::{AdmissionCoordinates, Inbox, InboxError, InboxStore, MessageId, SessionId, Value};
use std::collections::BTreeMap;

const PAGE_LIMIT: usize = 200;

impl<S: InboxStore> Inbox<S> {
    /// Read one stable input's exact admission coordinates.
    pub fn admission_coordinates_in(
        &self,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<AdmissionCoordinates, InboxError> {
        self.admission_coordinate_page(session, std::slice::from_ref(input))?
            .into_iter()
            .next()
            .ok_or_else(|| corrupt(input, "admission coordinates are absent"))
    }

    /// Read at most 200 identities from a Session in caller order, including
    /// repeated IDs. Duplicate admissions and malformed history in the owner fail.
    pub fn admission_coordinate_page(
        &self,
        session: &SessionId,
        inputs: &[MessageId],
    ) -> Result<Vec<AdmissionCoordinates>, InboxError> {
        if inputs.len() > PAGE_LIMIT {
            return Err(InboxError::CoordinatePageTooLong { limit: PAGE_LIMIT });
        }
        let Some(first) = inputs.first() else {
            return Ok(Vec::new());
        };
        let mut coordinates: BTreeMap<&str, (&MessageId, Option<AdmissionCoordinates>)> = inputs
            .iter()
            .map(|input| (input.as_str(), (input, None)))
            .collect();
        let wanted = serde_json::json!(inputs.iter().map(MessageId::as_str).collect::<Vec<_>>());
        let mut statement = self.store.connection().prepare(
            "SELECT seq, created, data,
                    CASE WHEN json_valid(data) THEN json_extract(data, '$.inputID') END,
                    aggregate_family = 'session' AND aggregate_id = ?2
             FROM event WHERE type = 'session.input.admitted.1'
               AND CASE WHEN json_valid(data)
                        THEN json_extract(data, '$.inputID') IN (SELECT value FROM json_each(?1))
                        ELSE aggregate_family = 'session' AND aggregate_id = ?2 END",
        )?;
        let mut rows = statement.query(rusqlite::params![wanted.to_string(), session.as_str()])?;
        while let Some(row) = rows.next()? {
            if !row.get::<_, bool>(4)? {
                return Err(corrupt(first, "admitted event belongs to another Session"));
            }
            let data: String = row.get(2)?;
            let value: Value = serde_json::from_str(&data).map_err(|error| {
                corrupt(
                    first,
                    format!("admitted event data is not valid JSON: {error}"),
                )
            })?;
            let queried: String = row.get(3)?;
            // SQLite reads the first duplicate JSON key; serde_json reads the
            // last. Keep the original decoder's identity corroboration.
            if value.get("inputID").and_then(Value::as_str) != Some(queried.as_str()) {
                return Err(corrupt(
                    first,
                    "admitted event identity disagrees with the requested input",
                ));
            }
            let (input, slot) = coordinates.get_mut(queried.as_str()).ok_or_else(|| {
                corrupt(
                    first,
                    "admitted event identity is outside the requested page",
                )
            })?;
            if slot.is_some() {
                return Err(corrupt(
                    input,
                    "expected exactly one admitted event for coordinates, found at least 2",
                ));
            }
            let sequence: i64 = row.get(0)?;
            let seq = u64::try_from(sequence).map_err(|_| {
                corrupt(
                    input,
                    format!("admitted event sequence {sequence} is negative"),
                )
            })?;
            *slot = Some(AdmissionCoordinates {
                seq,
                created_ms: row.get(1)?,
            });
        }
        inputs
            .iter()
            .map(|input| {
                coordinates
                    .get(input.as_str())
                    .and_then(|(_, coordinates)| *coordinates)
                    .ok_or_else(|| {
                        corrupt(
                            input,
                            "expected exactly one admitted event for coordinates, found 0",
                        )
                    })
            })
            .collect()
    }
}

fn corrupt(input: &MessageId, reason: impl Into<String>) -> InboxError {
    InboxError::Corruption {
        input: input.clone(),
        reason: reason.into(),
    }
}
