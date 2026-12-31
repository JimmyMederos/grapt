//! The record an answered question leaves its Session, and the one turn that
//! record may start. The record commits with the answer, under ids taken from
//! the question's own, so neither can happen twice.

use super::record_standing::Standing;
use super::*;
use grapt_types::FormId;

/// The `kind` in the metadata of an answered question's record.
pub const QUESTION_RECORD: &str = "question_record";

fn identity<T: std::str::FromStr>(prefix: &str, question: &FormId) -> Result<T, InboxError> {
    format!("{prefix}_{}", question.as_str())
        .parse()
        .map_err(|_| InboxError::PendingBound("question record identity"))
}

/// The input that records what became of `question`.
pub fn question_record(question: &FormId) -> Result<MessageId, InboxError> {
    identity("msg_question_result", question)
}

/// The input of the one wake `question`'s record may cause.
pub fn question_wake_input(question: &FormId) -> Result<MessageId, InboxError> {
    identity("msg_question_wake", question)
}

/// Whether the record of an answered question starts a turn of an idle Session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionWake {
    /// A turn was given the record, or its wake.
    Settled,
    /// A prompt comes first, and its turn reads the record.
    Waits,
    Due,
}

fn standing(
    connection: &rusqlite::Connection,
    session: &SessionId,
    question: &FormId,
) -> Result<QuestionWake, InboxError> {
    let wake: EventId = identity("evt_question_wake", question)?;
    let standing = Standing::read(connection, session, &question_record(question)?, &wake)?;
    // Unlike a command's end, an answer is its user's own act: it goes on after
    // a run that failed, and after one lost with its service, which no event
    // ends. Only a stop's hold keeps it waiting.
    let settled = !standing.unread
        || standing.woken
            && Inbox::pending_input_within(connection, session, &question_wake_input(question)?)?
                .is_none();
    Ok(if settled {
        QuestionWake::Settled
    } else if standing.queued || standing.starting() {
        QuestionWake::Waits
    } else {
        QuestionWake::Due
    })
}

impl Inbox {
    /// Record `text` as what became of `question`, in the transaction that
    /// settles it. The user who settled it is at work again, so the Session is
    /// no longer held by an earlier stop.
    pub fn record_question_within(
        tx: &GovernedTransaction<'_>,
        held: &HeldWriters,
        session: &SessionId,
        question: &FormId,
        text: &str,
        created_ms: i64,
    ) -> Result<AdmitOutcome, InboxError> {
        let record = question_record(question)?;
        super::native_mail_state::release_for_answer(tx, held, session, &record, created_ms)?;
        Self::admit_synthetic_within(
            tx,
            held,
            &SyntheticAdmitRequest {
                event_id: &identity("evt_question_result", question)?,
                session,
                input: &record,
                text,
                description: Some("Question answered"),
                metadata: Some(&json!({"kind": QUESTION_RECORD, "questionID": question.as_str()})),
                delivery: DeliveryMode::Steer,
                resume: false,
                created_ms,
            },
        )
    }
}

impl<S: InboxStore> Inbox<S> {
    /// Whether the record of `question` starts a turn of `session`, which the
    /// caller knows to be idle.
    pub fn question_wake(
        &self,
        session: &SessionId,
        question: &FormId,
    ) -> Result<QuestionWake, InboxError> {
        standing(self.store.connection(), session, question)
    }

    /// Admit `request` as the one wake the record of `question` may cause,
    /// under an event id of its own; `None` when it is not due any more. One
    /// admitted by a service that ended before its turn began is driven as
    /// admitted. A stop made after the answer refuses it
    /// ([`InboxError::NativeWakeHeld`]).
    pub fn admit_question_wake(
        &mut self,
        request: SyntheticAdmitRequest<'_>,
        question: &FormId,
    ) -> Result<Option<AdmitOutcome>, InboxError> {
        let event_id = identity("evt_question_wake", question)?;
        let held = self.store.held_writers();
        let tx = self.store.governed_transaction()?;
        if super::native_mail_state::held(&tx, request.session)? {
            return Err(InboxError::NativeWakeHeld);
        }
        if standing(&tx, request.session, question)? != QuestionWake::Due {
            return Ok(None);
        }
        if Inbox::pending_input_within(&tx, request.session, request.input)?.is_some() {
            let wake = WakeDisposition::WakeAdvised;
            return Ok(Some(AdmitOutcome::Reconciled { wake }));
        }
        let request = SyntheticAdmitRequest {
            event_id: &event_id,
            ..request
        };
        let outcome = Inbox::admit_synthetic_within(&tx, &held, &request)?;
        tx.commit()?.discard();
        Ok(Some(outcome))
    }

    /// Every answered question whose record no turn has read: what a service
    /// that ended in between still owes its Sessions.
    pub fn unread_questions(&self) -> Result<Vec<(SessionId, FormId)>, InboxError> {
        let mut query = self.store.connection().prepare(
            "SELECT session_id, json_extract(metadata_json, '$.questionID') FROM session_pending
             WHERE input_type = 'synthetic'
               AND CASE WHEN json_valid(metadata_json)
                        THEN json_extract(metadata_json, '$.kind') = ?1 END
             ORDER BY admitted_seq",
        )?;
        let rows = query.query_map([QUESTION_RECORD], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        let mut owed = Vec::new();
        for row in rows {
            let (session, question) = row?;
            // An id that does not parse names no question of this service.
            let question = question.and_then(|id| id.parse().ok());
            owed.extend(session.parse().ok().zip(question));
        }
        Ok(owed)
    }
}

#[cfg(test)]
mod tests;
