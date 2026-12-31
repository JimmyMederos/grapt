//! The record an answered question leaves its Session, and the one turn that
//! record may start. The record commits with the answer, under ids taken from
//! the question's own, so neither can happen twice. No other admission may take
//! such an id, so holding one proves who issued it.

use super::question_identity::{identity, is_record, question_record, RECORD, WAKE};
use super::*;
use grapt_types::FormId;
use rusqlite::OptionalExtension as _;

/// The `kind` in the metadata of an answered question's record.
pub const QUESTION_RECORD: &str = "question_record";

/// How many wakes a service may lose between taking one and starting its turn
/// before the answer is left to the next prompt.
pub const MAX_LOST_WAKES: u32 = 3;

/// Whether `input` may be taken here: a record only joins a turn that runs.
pub(super) fn may_promote(input: &PendingInput, scope: PromoteScope) -> bool {
    match scope {
        PromoteScope::Steer => true,
        PromoteScope::SteerAtIdle | PromoteScope::InputAtIdle => !is_record(&input.input),
    }
}

/// Whether the record of an answered question starts a turn of an idle Session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionWake {
    /// A turn was given the record, or its wake.
    Settled,
    /// A prompt comes first, and its turn reads the record.
    Waits,
    /// This input is the wake to admit, or to drive if it was admitted already.
    Due(MessageId),
}

/// One wake of a question. A second exists only if the turn of the first was
/// never started, because its service ended after taking it.
struct Wake {
    input: MessageId,
    event: EventId,
}

enum WakeState {
    /// Not admitted, or admitted and not taken.
    Open,
    /// Taken, and no run of the Session started since.
    Lost,
    Ran,
}

impl Wake {
    fn nth(question: &FormId, attempt: u32) -> Result<Self, InboxError> {
        let (input, event) = match attempt {
            1 => (WAKE.to_owned(), "evt_question_wake_".to_owned()),
            later => (
                format!("{WAKE}{later}_"),
                format!("evt_question_wake_{later}_"),
            ),
        };
        Ok(Self {
            input: identity(&input, question)?,
            event: identity(&event, question)?,
        })
    }

    fn state(
        &self,
        connection: &rusqlite::Connection,
        session: &SessionId,
        question: &FormId,
    ) -> Result<WakeState, InboxError> {
        let issued: Option<bool> = connection
            .query_row(
                "SELECT aggregate_family = 'session' AND aggregate_id = ?2
                   AND type = 'session.input.admitted.1'
                   AND CASE WHEN typeof(data) = 'text' AND json_valid(data)
                       THEN json_extract(data, '$.inputID') IS ?3
                        AND json_extract(data, '$.input.type') IS 'synthetic'
                        AND json_extract(data, '$.input.data.metadata.questionID') IS ?4
                       ELSE 0 END
                 FROM event WHERE id = ?1",
                rusqlite::params![
                    self.event.as_str(),
                    session.as_str(),
                    self.input.as_str(),
                    question.as_str()
                ],
                |row| row.get(0),
            )
            .optional()?;
        match issued {
            None => return Ok(WakeState::Open),
            Some(true) => {}
            Some(false) => {
                return Err(InboxError::Corruption {
                    input: self.input.clone(),
                    reason: "its admission is not the wake of this question".into(),
                })
            }
        }
        if Inbox::pending_input_within(connection, session, &self.input)?.is_some() {
            return Ok(WakeState::Open);
        }
        let started: Option<bool> = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM event
                     WHERE aggregate_family = 'session' AND aggregate_id = ?1
                       AND type IN ('session.execution.started.1',
                           'session.execution.succeeded.1', 'session.execution.failed.1',
                           'session.execution.interrupted.1')
                       AND seq > message.seq)
                 FROM session_message message WHERE session_id = ?1 AND id = ?2",
                rusqlite::params![session.as_str(), self.input.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match started {
            Some(false) => WakeState::Lost,
            Some(true) | None => WakeState::Ran,
        })
    }
}

/// Unlike a command's end, an answer is its user's own act: it goes on after a
/// run that failed, and after one lost with its service, which no event ends.
/// Only a stop's hold keeps it waiting. The caller that starts a turn on this
/// holds the Session, so an input taken and not running yet is nobody's turn.
fn standing(
    connection: &rusqlite::Connection,
    session: &SessionId,
    question: &FormId,
) -> Result<QuestionWake, InboxError> {
    let (unread, queued): (bool, bool) = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_pending WHERE session_id = ?1 AND id = ?2),
           EXISTS(SELECT 1 FROM session_pending WHERE session_id = ?1 AND input_type = 'user')",
        rusqlite::params![session.as_str(), question_record(question)?.as_str()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if !unread {
        return Ok(QuestionWake::Settled);
    }
    for attempt in 1..=MAX_LOST_WAKES {
        let wake = Wake::nth(question, attempt)?;
        match wake.state(connection, session, question)? {
            WakeState::Open if queued => return Ok(QuestionWake::Waits),
            WakeState::Open => return Ok(QuestionWake::Due(wake.input)),
            WakeState::Lost => {}
            WakeState::Ran => return Ok(QuestionWake::Settled),
        }
    }
    Ok(QuestionWake::Settled)
}

/// One page of the answers no turn has read, in the order of their ids.
#[derive(Debug, Default)]
pub struct UnreadAnswers {
    pub questions: Vec<(SessionId, FormId)>,
    /// Records that are not what their identity says, each named with why.
    pub skipped: Vec<String>,
    /// Where the next page starts; `None` after the last one.
    pub next: Option<String>,
}

const MAX_UNREAD_PAGE: usize = 64;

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
        let admitted = Self::admit_owned_synthetic_within(
            tx,
            held,
            &SyntheticAdmitRequest {
                event_id: &identity("evt_question_result_", question)?,
                session,
                input: &record,
                text,
                description: Some("Question answered"),
                metadata: Some(&json!({"kind": QUESTION_RECORD, "questionID": question.as_str()})),
                delivery: DeliveryMode::Steer,
                resume: false,
                created_ms,
            },
            false,
        )?;
        // A question settles once, so nothing can have recorded it before.
        match admitted {
            AdmitOutcome::Admitted { .. } => Ok(admitted),
            AdmitOutcome::Reconciled { .. } => Err(InboxError::ReservedInput { input: record }),
        }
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

    /// Admit `request` as the wake [`Self::question_wake`] says is due, under
    /// an event id of its own; `None` when it is not due any more. One
    /// admitted by a service that ended before taking it is driven as
    /// admitted. A stop made after the answer refuses it
    /// ([`InboxError::NativeWakeHeld`]).
    pub fn admit_question_wake(
        &mut self,
        request: SyntheticAdmitRequest<'_>,
        question: &FormId,
    ) -> Result<Option<AdmitOutcome>, InboxError> {
        let held = self.store.held_writers();
        let tx = self.store.governed_transaction()?;
        if super::native_mail_state::held(&tx, request.session)? {
            return Err(InboxError::NativeWakeHeld);
        }
        match standing(&tx, request.session, question)? {
            QuestionWake::Due(input) if &input == request.input => {}
            QuestionWake::Due(_) | QuestionWake::Waits | QuestionWake::Settled => return Ok(None),
        }
        // Its admission was found to be this question's own above.
        if Inbox::pending_input_within(&tx, request.session, request.input)?.is_some() {
            let wake = WakeDisposition::WakeAdvised;
            return Ok(Some(AdmitOutcome::Reconciled { wake }));
        }
        let event_id: EventId = request
            .input
            .as_str()
            .replacen("msg_", "evt_", 1)
            .parse()
            .map_err(|_| InboxError::PendingBound("question wake identity"))?;
        let request = SyntheticAdmitRequest {
            event_id: &event_id,
            ..request
        };
        let outcome = Inbox::admit_owned_synthetic_within(&tx, &held, &request, false)?;
        tx.commit()?.discard();
        Ok(Some(outcome))
    }

    /// The answered questions whose record no turn has read, after `after`:
    /// what a service that ended in between still owes its Sessions. A record
    /// that its owner did not issue is skipped, not trusted and not fatal.
    pub fn unread_answers(&self, after: Option<&str>) -> Result<UnreadAnswers, InboxError> {
        let mut query = self.store.connection().prepare(
            "SELECT CASE WHEN typeof(id) = 'text' AND length(CAST(id AS BLOB)) <= 512 THEN id END,
                    CASE WHEN typeof(session_id) = 'text'
                          AND length(CAST(session_id AS BLOB)) <= 512 THEN session_id END,
                    EXISTS(SELECT 1 FROM event
                        WHERE event.id = 'evt_' || substr(session_pending.id, 5)
                          AND aggregate_family = 'session'
                          AND aggregate_id = session_pending.session_id
                          AND seq = session_pending.admitted_seq
                          AND type = 'session.input.admitted.1')
             FROM session_pending
             WHERE id > ?1 AND id < ?2 AND input_type = 'synthetic'
             ORDER BY id LIMIT ?3",
        )?;
        // The first identity past every record's: `_` is followed by `` ` ``.
        let end = format!("{}`", RECORD.trim_end_matches('_'));
        let limit = i64::try_from(MAX_UNREAD_PAGE).unwrap_or(i64::MAX);
        let rows = query.query_map(
            rusqlite::params![after.unwrap_or(RECORD), end, limit],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )?;
        let (mut page, mut read) = (UnreadAnswers::default(), 0);
        for row in rows {
            let (id, session, issued) = row?;
            read += 1;
            let question = id
                .as_deref()
                .and_then(|id| id.strip_prefix(RECORD))
                .and_then(|question| question.parse().ok());
            let session = session.and_then(|session| session.parse().ok());
            match (session, question, issued) {
                (Some(session), Some(question), true) => page.questions.push((session, question)),
                _ => page.skipped.push(format!(
                    "{} was not issued for an answer",
                    id.as_deref().unwrap_or("a record of unreadable identity")
                )),
            }
            page.next = id.or(page.next);
        }
        if read < MAX_UNREAD_PAGE {
            page.next = None;
        }
        Ok(page)
    }

    /// Hold `session` again if an answer lifted the stop that is still being
    /// made: a question asked before the stop reached its call, and answered
    /// before the stop withdrew it, does not undo the stop.
    pub fn hold_again_after_answer(
        &mut self,
        session: &SessionId,
        created_ms: i64,
    ) -> Result<bool, InboxError> {
        let held = self.store.held_writers();
        let tx = self.store.governed_transaction()?;
        let lifted = super::native_mail_state::lifted_by(&tx, session)?
            .is_some_and(|input| input.starts_with(RECORD));
        if lifted {
            super::native_mail_state::pause(&tx, &held, session, created_ms)?;
        }
        tx.commit()?.discard();
        Ok(lifted)
    }
}

#[cfg(test)]
mod tests;
