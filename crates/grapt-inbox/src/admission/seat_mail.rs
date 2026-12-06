//! A StateEngine seat's mail wake, decided and admitted in one transaction:
//! a stop that holds the Session refuses it, and a mail wake still pending
//! there stands for every later notice instead of admitting another. A held
//! Session never promotes one either, even one admitted before its hold.
use super::*;
use rusqlite::OptionalExtension;

/// The metadata key that marks a seat's mail wake and names its notice.
/// Caller-controlled, so it may only ever restrict an input: one carrying it
/// waits out a stop's hold, and is never driven again once promoted.
pub const SEAT_MAIL_WAKE: &str = "stateengine_mail_wake";

/// The JSON path of [`SEAT_MAIL_WAKE`] in an input's metadata.
const MARKER_PATH: &str = "$.stateengine_mail_wake";

/// The pending mail wake of `?1`. Only identity and order are read, never
/// another input's text.
const PENDING_MAIL_WAKE: &str = "SELECT CASE WHEN length(CAST(id AS BLOB)) <= 512 THEN id END,
            admitted_seq
     FROM session_pending
     WHERE session_id = ?1 AND input_type = 'synthetic'
       AND metadata_json IS NOT NULL AND json_valid(metadata_json)
       AND json_type(metadata_json, ?2) IS NOT NULL
     ORDER BY admitted_seq, id LIMIT 1";

/// What a seat mail wake admission found.
#[derive(Debug, PartialEq, Eq)]
pub enum SeatMailWake {
    /// This notice's wake, admitted now.
    Admitted(AdmitOutcome),
    /// A mail wake, this notice's or an earlier one's, is still pending and
    /// stands for this notice.
    Pending { input: MessageId, seq: u64 },
    /// This notice's wake was admitted and has been taken: nothing to drive.
    Settled,
}

/// Whether `input` is a seat's mail wake.
pub(super) fn marks_seat_mail_wake(input: &PendingInput) -> bool {
    input.kind == PromotedInputKind::Synthetic
        && input
            .metadata
            .as_ref()
            .is_some_and(|metadata| metadata.get(SEAT_MAIL_WAKE).is_some())
}

impl<S: InboxStore> Inbox<S> {
    /// Admit `request` as a seat's mail wake, unless a stop holds the Session
    /// ([`InboxError::NativeWakeHeld`]), a mail wake is still pending there,
    /// or this one already exists.
    pub fn admit_seat_mail_wake(
        &mut self,
        request: SyntheticAdmitRequest<'_>,
    ) -> Result<SeatMailWake, InboxError> {
        if request
            .metadata
            .is_none_or(|metadata| metadata.get(SEAT_MAIL_WAKE).is_none())
        {
            return Err(InboxError::PendingBound("seat mail wake marker"));
        }
        let held = self.store.held_writers();
        let tx = self.store.governed_transaction()?;
        if super::native_mail_state::held(&tx, request.session)? {
            return Err(InboxError::NativeWakeHeld);
        }
        if let Some((input, seq)) = pending_within(&tx, request.session)? {
            return Ok(SeatMailWake::Pending { input, seq });
        }
        if Inbox::find_existing(&tx, request.session, request.input)?.is_some() {
            return Ok(SeatMailWake::Settled);
        }
        let outcome = Inbox::admit_synthetic_within(&tx, &held, &request)?;
        tx.commit()?.discard();
        Ok(SeatMailWake::Admitted(outcome))
    }

    /// The mail wake still pending on `session` and free to run. A held
    /// Session reports none: its wake waits for its user, not for a retry.
    pub fn pending_seat_mail_wake(
        &self,
        session: &SessionId,
    ) -> Result<Option<MessageId>, InboxError> {
        let connection = self.store.connection();
        if super::native_mail_state::held(connection, session)? {
            return Ok(None);
        }
        Ok(pending_within(connection, session)?.map(|(input, _)| input))
    }

    /// Whether a stop holds `session` and `input` is a seat's mail wake: a
    /// drain that wake started must promote nothing, not even queued human
    /// input, which would lift the hold.
    pub fn seat_mail_wake_held(
        &self,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<bool, InboxError> {
        Ok(
            super::native_mail_state::held(self.store.connection(), session)?
                && self.is_seat_mail_wake(session, input)?,
        )
    }

    /// Whether `input`, pending or promoted, is a seat's mail wake.
    pub fn is_seat_mail_wake(
        &self,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<bool, InboxError> {
        let marked: Option<i64> = self
            .store
            .connection()
            .query_row(
                "SELECT 1 FROM (
                     SELECT metadata_json FROM session_pending
                     WHERE id = ?1 AND session_id = ?2 AND input_type = 'synthetic'
                     UNION ALL
                     SELECT metadata_json FROM session_message
                     WHERE id = ?1 AND session_id = ?2 AND type = 'synthetic')
                 WHERE metadata_json IS NOT NULL AND json_valid(metadata_json)
                   AND json_type(metadata_json, ?3) IS NOT NULL
                 LIMIT 1",
                rusqlite::params![input.as_str(), session.as_str(), MARKER_PATH],
                |row| row.get(0),
            )
            .optional()?;
        Ok(marked.is_some())
    }

    /// Whether `input` is a seat's mail wake that `session` has already
    /// promoted. An execution started for it has no work of its own left.
    pub fn seat_mail_wake_promoted(
        &self,
        session: &SessionId,
        input: &MessageId,
    ) -> Result<bool, InboxError> {
        let promoted: Option<i64> = self
            .store
            .connection()
            .query_row(
                "SELECT 1 FROM session_message
                 WHERE id = ?1 AND session_id = ?2 AND type = 'synthetic'
                   AND metadata_json IS NOT NULL AND json_valid(metadata_json)
                   AND json_type(metadata_json, ?3) IS NOT NULL",
                rusqlite::params![input.as_str(), session.as_str(), MARKER_PATH],
                |row| row.get(0),
            )
            .optional()?;
        Ok(promoted.is_some())
    }
}

fn pending_within(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Option<(MessageId, u64)>, InboxError> {
    let pending: Option<(Option<String>, i64)> = connection
        .query_row(
            PENDING_MAIL_WAKE,
            rusqlite::params![session.as_str(), MARKER_PATH],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((raw, seq)) = pending else {
        return Ok(None);
    };
    let input = raw
        .and_then(|raw| raw.parse().ok())
        .ok_or(InboxError::PendingBound("invalid input id"))?;
    let seq =
        u64::try_from(seq).map_err(|_| InboxError::PendingBound("negative admission sequence"))?;
    Ok(Some((input, seq)))
}
