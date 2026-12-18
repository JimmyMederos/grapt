//! Locating and reconciling an existing admission for an input id, under
//! the admitting transaction. Moved unchanged out of `admission.rs` under
//! the workspace god-file ceiling.
use super::*;

type PendingAdmissionRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
);
type PromotedAdmissionRow = (String, String, String, Option<String>, Option<String>);

pub(super) struct ExistingAdmission {
    pub(super) session: String,
    pub(super) input_type: String,
    pub(super) delivery: String,
    pub(super) text: String,
    pub(super) description: Option<String>,
    pub(super) metadata: Option<Value>,
    /// Terminal without a message: a retired synthetic resume, or a user
    /// input its sender withdrew. An exact retry settles without a wake.
    pub(super) retired: bool,
}

impl Inbox {
    /// Locate an existing admission for this input UNDER the caller's
    /// transaction. Pending row wins; otherwise the durable admitted event,
    /// strictly decoded and corroborated by exactly one projected user
    /// message. Absent everywhere → None (fresh admission).
    pub(super) fn find_existing(
        tx: &Transaction<'_>,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<Option<ExistingAdmission>, InboxError> {
        if let Some(admission) = Self::pending_admission(tx, input)? {
            return Ok(Some(admission));
        }
        if let Some(admission) = Self::compaction_admission(tx, session, input)? {
            return Ok(Some(admission));
        }
        let corrupt = |reason: String| InboxError::Corruption {
            input: input.clone(),
            reason,
        };

        // Exact IDs stay reserved across Sessions. A malformed row whose ID
        // cannot be read can implicate only the Session that owns it.
        let mut stmt = tx.prepare(
            "SELECT CASE WHEN typeof(data) = 'text' AND length(CAST(data AS BLOB)) <= ?3
                         THEN data END,
                    CASE WHEN aggregate_family = 'session'
                              AND length(CAST(aggregate_id AS BLOB)) <= 512
                         THEN aggregate_id END
             FROM event
             WHERE type = 'session.input.admitted.1'
               AND CASE WHEN json_valid(data)
                        THEN json_extract(data, '$.inputID') = ?1
                        ELSE aggregate_id = ?2 END
             LIMIT 2",
        )?;
        let mut rows = stmt.query(rusqlite::params![
            input.as_str(),
            session.as_str(),
            MAX_ADMISSION_EVENT_BYTES,
        ])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let raw: Option<String> = row.get(0)?;
        let owner: Option<String> = row.get(1)?;
        if rows.next()?.is_some() {
            return Err(corrupt("more than one admitted event for one input".into()));
        }
        let raw = raw.ok_or_else(|| corrupt("admitted event is unreadable or oversized".into()))?;
        let admission = Self::decode_admission(input, &raw)?;
        if owner.as_deref() != Some(admission.session.as_str()) {
            return Err(corrupt(
                "the admitted event has a different aggregate".into(),
            ));
        }
        Self::corroborate_admission(tx, input, admission)
    }

    fn pending_admission(
        tx: &Transaction<'_>,
        input: &MessageId,
    ) -> Result<Option<ExistingAdmission>, InboxError> {
        let pending: Option<PendingAdmissionRow> = tx
            .query_row(
                "SELECT session_id, input_type, delivery, text, description, metadata_json
                 FROM session_pending WHERE id = ?1",
                [input.as_str()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .map(Some)
            .or_else(|e| {
                if e == rusqlite::Error::QueryReturnedNoRows {
                    Ok(None)
                } else {
                    Err(e)
                }
            })?;
        let Some((session, input_type, delivery, text, description, metadata)) = pending else {
            return Ok(None);
        };
        let metadata = metadata
            .map(|raw| serde_json::from_str(&raw))
            .transpose()
            .map_err(|error| InboxError::Corruption {
                input: input.clone(),
                reason: format!("pending metadata is corrupt: {error}"),
            })?;
        Ok(Some(ExistingAdmission {
            session,
            input_type,
            delivery,
            text,
            description,
            metadata,
            retired: false,
        }))
    }

    fn compaction_admission(
        tx: &Transaction<'_>,
        owner: &SessionId,
        input: &MessageId,
    ) -> Result<Option<ExistingAdmission>, InboxError> {
        let corrupt = |reason: String| InboxError::Corruption {
            input: input.clone(),
            reason,
        };

        // A compaction id stays reserved after its request settles and its
        // pending row is gone: its own admission event owns the identity, in
        // every Session and against every input type.
        // Bounded before anything is allocated: at most two rows, and only
        // the owning Session's bounded identity, never the payload. A second
        // row is a duplicate; a malformed, oversized or missing identity is
        // NULL. Both are corruption.
        let compactions: Vec<Option<String>> = tx
            .prepare(
                "SELECT CASE WHEN aggregate_family = 'session' AND json_valid(data) = 1
                        THEN CASE WHEN json_type(data, '$.sessionID') = 'text'
                               AND json_extract(data, '$.sessionID') = aggregate_id
                               AND length(CAST(aggregate_id AS BLOB)) <= 512
                             THEN json_extract(data, '$.sessionID') END END
                 FROM event
                 WHERE type = 'session.compaction.admitted.1'
                   AND CASE WHEN json_valid(data)
                            THEN json_extract(data, '$.inputID') = ?1
                            ELSE aggregate_id = ?2 END
                 LIMIT 2",
            )?
            .query_map(rusqlite::params![input.as_str(), owner.as_str()], |r| {
                r.get::<_, Option<String>>(0)
            })?
            .collect::<Result<_, _>>()?;
        let Some(session) = compactions.first() else {
            return Ok(None);
        };
        if compactions.len() > 1 {
            return Err(corrupt(
                "more than one compaction admission for one id".into(),
            ));
        }
        let session = session.as_ref().ok_or_else(|| {
            corrupt("compaction admission is malformed or its Session is oversized".into())
        })?;
        Ok(Some(ExistingAdmission {
            session: session.clone(),
            input_type: "compaction".to_owned(),
            delivery: "queue".to_owned(),
            text: String::new(),
            description: None,
            metadata: None,
            retired: false,
        }))
    }

    fn decode_admission(input: &MessageId, raw: &str) -> Result<ExistingAdmission, InboxError> {
        let corrupt = |reason: String| InboxError::Corruption {
            input: input.clone(),
            reason,
        };

        let data: Value = serde_json::from_str(raw)
            .map_err(|e| corrupt(format!("admitted event data is not valid JSON: {e}")))?;
        let session = data
            .get("sessionID")
            .and_then(Value::as_str)
            .ok_or_else(|| corrupt("admitted event has no sessionID".into()))?;
        let delivery = data
            .pointer("/input/delivery")
            .and_then(Value::as_str)
            .ok_or_else(|| corrupt("admitted event has no input.delivery".into()))?;
        if delivery_from_str(delivery).is_none() {
            return Err(corrupt(format!(
                "delivery {delivery:?} outside the closed vocabulary"
            )));
        }
        let text = data
            .pointer("/input/data/text")
            .and_then(Value::as_str)
            .ok_or_else(|| corrupt("admitted event has no input.data.text".into()))?;
        let input_type = data
            .pointer("/input/type")
            .and_then(Value::as_str)
            .ok_or_else(|| corrupt("admitted event has no input.type".into()))?;
        if PromotedInputKind::from_str(input_type).is_none() {
            return Err(corrupt(format!(
                "active input type {input_type:?} is invalid"
            )));
        }
        if input_type == "synthetic"
            && data
                .pointer("/input/rustAuthorized")
                .and_then(Value::as_bool)
                != Some(true)
        {
            return Err(corrupt(
                "legacy synthetic admission is not active input".into(),
            ));
        }
        let description = data
            .pointer("/input/data/description")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let metadata = data.pointer("/input/data/metadata").cloned();

        Ok(ExistingAdmission {
            session: session.to_owned(),
            input_type: input_type.to_owned(),
            delivery: delivery.to_owned(),
            text: text.to_owned(),
            description,
            metadata,
            retired: false,
        })
    }

    fn corroborate_admission(
        tx: &Transaction<'_>,
        input: &MessageId,
        mut admission: ExistingAdmission,
    ) -> Result<Option<ExistingAdmission>, InboxError> {
        let corrupt = |reason: String| InboxError::Corruption {
            input: input.clone(),
            reason,
        };

        // Corroborate the projected user message (post-promotion truth).
        let messages: Vec<PromotedAdmissionRow> = tx
            .prepare(
                "SELECT session_id, type, text, description, metadata_json
                 FROM session_message WHERE id = ?1 AND type IN ('user', 'synthetic')",
            )?
            .query_map([input.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<Result<_, _>>()?;
        match messages.as_slice() {
            [] => {
                // A retired synthetic auto-resume input is a valid terminal
                // outcome: its `session_pending` slot was freed without
                // promoting a message, and exact-key retries reconcile cleanly.
                if admission.input_type == "synthetic"
                    && Self::is_retired_resume_input_within(tx, &admission.session, input)?
                {
                    admission.retired = true;
                    return Ok(Some(admission));
                }
                // So is a user input its sender withdrew while it was queued:
                // its own Session's withdrawal fact freed the slot, and an
                // exact retry settles without running it.
                if admission.input_type == "user" && was_withdrawn(tx, &admission.session, input)? {
                    admission.retired = true;
                    return Ok(Some(admission));
                }
                Err(corrupt(
                    "admitted event exists but neither pending row nor projected message".into(),
                ))
            }
            [(
                message_session,
                message_type,
                message_text,
                message_description,
                message_metadata,
            )] => {
                let message_metadata = message_metadata
                    .as_ref()
                    .map(|raw| serde_json::from_str::<Value>(raw))
                    .transpose()
                    .map_err(|error| corrupt(format!("projected metadata is corrupt: {error}")))?;
                if message_session != &admission.session
                    || message_type != &admission.input_type
                    || message_text != &admission.text
                    || message_description != &admission.description
                    || message_metadata != admission.metadata
                {
                    return Err(corrupt(
                        "projected message disagrees with the admitted event".into(),
                    ));
                }
                admission.retired = admission.input_type == "synthetic"
                    && Self::is_retired_resume_input_within(tx, &admission.session, input)?;
                Ok(Some(admission))
            }
            _ => Err(corrupt(format!(
                "{} projected messages for one input",
                messages.len()
            ))),
        }
    }

    fn is_retired_resume_input_within(
        tx: &Transaction<'_>,
        session: &str,
        input: &MessageId,
    ) -> Result<bool, InboxError> {
        use rusqlite::OptionalExtension as _;
        let active: Option<i64> = tx
            .query_row(
                "SELECT active FROM session_resume_input
                 WHERE session_id = ?1 AND input_id = ?2",
                rusqlite::params![session, input.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(active == Some(0))
    }

    pub(super) fn reconcile_user(
        request: &AdmitRequest<'_>,
        existing: ExistingAdmission,
        wake: WakeDisposition,
        image_metadata: Option<&Value>,
    ) -> Result<AdmitOutcome, InboxError> {
        if existing.session != request.session.as_str() {
            return Err(InboxError::Conflict {
                input: request.input.clone(),
                differs: "session",
            });
        }
        if existing.delivery != delivery_str(request.delivery) {
            return Err(InboxError::Conflict {
                input: request.input.clone(),
                differs: "delivery",
            });
        }
        if existing.text != request.text {
            return Err(InboxError::Conflict {
                input: request.input.clone(),
                differs: "text",
            });
        }
        if existing.input_type != "user"
            || existing.description.is_some()
            || existing.metadata.as_ref() != image_metadata
        {
            return Err(InboxError::Conflict {
                input: request.input.clone(),
                differs: "type",
            });
        }
        // A withdrawn input is terminal: its retry never wakes a run.
        let wake = if existing.retired {
            WakeDisposition::Settled
        } else {
            wake
        };
        Ok(AdmitOutcome::Reconciled { wake })
    }
}

/// An input is withdrawn from one Session at most once, so the pair names
/// the fact: another Session's withdrawal of the same id never collides.
///
/// Both ids may hold underscores, so the Session's byte length leads it:
/// `(ses_a, msg_b_msg_c)` and `(ses_a_msg_b, msg_c)` name distinct facts.
pub(super) fn withdrawal_event(session: &str, input: &MessageId) -> Result<EventId, InboxError> {
    format!(
        "evt_input_withdrawn_{}_{session}_{}",
        session.len(),
        input.as_str()
    )
    .parse()
    .map_err(|_| InboxError::PendingBound("withdrawn input identity"))
}

/// The most bytes a withdrawal's payload may hold: two ids and their keys.
const MAX_WITHDRAWAL_EVENT_BYTES: i64 = 4 * 1024;

/// Whether `session` withdrew `input`, under the caller's transaction.
///
/// The fact is read whole: a row under the withdrawal's id that is not this
/// Session's `session.input.withdrawn` naming exactly this Session and
/// input is corruption, never a settlement.
pub(super) fn was_withdrawn(
    tx: &Transaction<'_>,
    session: &str,
    input: &MessageId,
) -> Result<bool, InboxError> {
    use rusqlite::OptionalExtension as _;
    let corrupt = |reason: &str| InboxError::Corruption {
        input: input.clone(),
        reason: format!("withdrawal fact {reason}"),
    };
    let row: Option<(String, String, String, Option<String>)> = tx
        .query_row(
            "SELECT type, aggregate_family, aggregate_id,
                    CASE WHEN typeof(data) = 'text' AND length(CAST(data AS BLOB)) <= ?2
                         THEN data END
             FROM event WHERE id = ?1",
            rusqlite::params![
                withdrawal_event(session, input)?.as_str(),
                MAX_WITHDRAWAL_EVENT_BYTES
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((kind, family, aggregate, data)) = row else {
        return Ok(false);
    };
    if kind != "session.input.withdrawn.1" || family != "session" || aggregate != session {
        return Err(corrupt("is not this Session's input withdrawal"));
    }
    let data = data.ok_or_else(|| corrupt("payload is unreadable or oversized"))?;
    let data: Value =
        serde_json::from_str(&data).map_err(|_| corrupt("payload is not a JSON object"))?;
    if data.get("sessionID").and_then(Value::as_str) != Some(session) {
        return Err(corrupt("payload names another Session"));
    }
    if data.get("inputID").and_then(Value::as_str) != Some(input.as_str()) {
        return Err(corrupt("payload names another input"));
    }
    Ok(true)
}

impl<S: InboxStore> Inbox<S> {
    /// Recover the immutable mode of a stable retry before applying a new default.
    /// The ordinary admission still validates the complete identity and content.
    pub fn admitted_delivery(
        &mut self,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<Option<DeliveryMode>, InboxError> {
        let tx = self.store.governed_transaction()?;
        let delivery = Inbox::find_existing(&tx, session, input)?
            .map(|existing| {
                delivery_from_str(&existing.delivery).ok_or_else(|| InboxError::Corruption {
                    input: input.clone(),
                    reason: "stored admission delivery is outside the closed vocabulary".into(),
                })
            })
            .transpose()?;
        tx.commit()?.discard();
        Ok(delivery)
    }
}

/// Which promoted input an admission row holds: a typed user input, or
/// authorized synthetic work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromotedInputKind {
    User,
    Synthetic,
}

impl PromotedInputKind {
    pub(super) fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "user" => Some(Self::User),
            "synthetic" => Some(Self::Synthetic),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::withdrawal_event;
    use grapt_types::MessageId;

    #[test]
    fn a_withdrawal_id_names_its_session_and_input_unambiguously(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let split_late: MessageId = "msg_b_msg_c".parse()?;
        let split_early: MessageId = "msg_c".parse()?;
        let late = withdrawal_event("ses_a", &split_late)?;
        let early = withdrawal_event("ses_a_msg_b", &split_early)?;
        assert_ne!(
            late, early,
            "two withdrawals that differ only in where the ids split share an id"
        );
        assert_eq!(late.as_str(), "evt_input_withdrawn_5_ses_a_msg_b_msg_c");
        assert_eq!(early.as_str(), "evt_input_withdrawn_11_ses_a_msg_b_msg_c");
        Ok(())
    }
}
