//! Durable native wake eligibility, read and changed under the input transaction.
use super::*;
use crate::inbox::event::native_mail::{decode_state, validate_state, NativeMailState};
use rusqlite::OptionalExtension;

/// The metadata key that marks a seat's mail wake and names its notice.
/// Caller-controlled, so it may only ever restrict an input: one carrying it
/// waits out a stop's hold, and is never driven again once promoted.
pub const SEAT_MAIL_WAKE: &str = "stateengine_mail_wake";

/// Explicit host authority releases only the exact observed stop generation.
#[derive(Debug)]
pub struct NativeMailResume<'a> {
    pub session: &'a SessionId,
    pub hold: &'a EventId,
    pub target: &'a EventId,
    pub binding: &'a str,
    pub event: &'a EventId,
    pub created_ms: i64,
}

impl NativeMailState {
    fn available(&self) -> bool {
        !self.held && (self.target.is_none() || self.binding.is_some())
    }
}

/// Whether a stop holds `session`, read on the caller's transaction.
pub(super) fn held(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<bool, InboxError> {
    Ok(latest(connection, session)?.1.held)
}

fn latest(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<(Option<EventId>, NativeMailState), InboxError> {
    let row: Option<(String, String)> = connection
        .query_row(
            "SELECT CASE WHEN length(CAST(id AS BLOB))<=2048 THEN id END, CASE WHEN length(CAST(data AS BLOB))<=4096 THEN data END
         FROM event WHERE aggregate_family='session' AND aggregate_id=?1
           AND type='session.native-mail-state.1' ORDER BY seq DESC LIMIT 1",
            [session.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, raw)) = row else {
        return Ok((
            None,
            NativeMailState {
                session_id: session.clone(),
                held: false,
                human_resumed: false,
                target: None,
                binding: None,
            },
        ));
    };
    let value: Value = serde_json::from_str(&raw)
        .map_err(|_| InboxError::PendingBound("native mail state encoding"))?;
    let state = decode_state(&value).map_err(InboxError::PendingBound)?;
    if state.session_id != *session {
        return Err(InboxError::PendingBound("native mail state session"));
    }
    Ok((
        Some(
            id.parse()
                .map_err(|_| InboxError::PendingBound("native mail state identity"))?,
        ),
        state,
    ))
}

pub(super) fn human_resumed(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<bool, InboxError> {
    Ok(latest(connection, session)?.1.human_resumed)
}

fn binding_matches(
    connection: &rusqlite::Connection,
    session: &SessionId,
    binding: &str,
) -> Result<bool, InboxError> {
    let raw: Option<String> = connection
        .query_row(
            "SELECT CASE WHEN length(CAST(value AS BLOB))<=65536 THEN value END
         FROM instruction_entry WHERE session_id=?1 AND key='stateengine-identity' AND removed=0",
            [session.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(false);
    };
    let expectation = grapt_store::MailBindingExpectation::new(
        grapt_types::InstructionKey::new("stateengine-identity")
            .ok_or(InboxError::PendingBound("native mail binding key"))?,
        raw,
    )?;
    Ok(expectation.fingerprint() == binding)
}

pub(super) fn notice_target(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Option<(EventId, String, bool)>, InboxError> {
    let (_, state) = latest(connection, session)?;
    let (Some(target), Some(binding)) = (state.target, state.binding) else {
        return Ok(None);
    };
    if !binding_matches(connection, session, &binding)? {
        return Err(InboxError::PendingBound(
            "native mail target binding changed",
        ));
    }
    Ok(Some((target, binding, state.held)))
}

/// The event a selection writes to revoke one superseded target.
fn revocation(old: &SessionId, selection: &EventId) -> Result<EventId, InboxError> {
    format!("evt_native_revoke_{}_{}", old.as_str(), selection.as_str())
        .parse()
        .map_err(|_| InboxError::PendingBound("native mail revocation identity"))
}

fn append(
    tx: &GovernedTransaction<'_>,
    held: &HeldWriters,
    session: &SessionId,
    event: &EventId,
    state: &NativeMailState,
    created_ms: i64,
) -> Result<(), InboxError> {
    if session.as_str().len() > 512
        || event.as_str().len() > 2048
        || state
            .target
            .as_ref()
            .is_some_and(|id| id.as_str().len() > 512)
    {
        return Err(InboxError::PendingBound("native mail state identities"));
    }
    let aggregate = AggregateId::Session(session.clone());
    let data = json!({"sessionID":state.session_id.as_str(),"held":state.held,"humanResume":state.human_resumed,"target":state.target.as_ref().map(EventId::as_str),"binding":state.binding});
    validate_state(&data).map_err(InboxError::PendingBound)?;
    if data.to_string().len() > 4096 {
        return Err(InboxError::PendingBound("native mail state bytes"));
    }
    EventStore::append_within(
        tx,
        AppendInput {
            id: event,
            aggregate: aggregate.clone(),
            writer: held.token(&aggregate)?,
            kind_name: "session.native-mail-state",
            version: EventVersion::new(1).ok_or(InboxError::Version)?,
            created_ms,
            data: &data,
        },
        &mut [&mut InboxProjector],
    )?;
    Ok(())
}

pub(super) fn pause(
    tx: &GovernedTransaction<'_>,
    held: &HeldWriters,
    session: &SessionId,
    created_ms: i64,
) -> Result<(), InboxError> {
    let (previous, mut state) = latest(tx, session)?;
    // Every explicit stop fences earlier resume requests, even when already held.
    // The committed sequence keeps consecutive stops bounded instead of nesting
    // the entire previous event identity into the next one.
    let pause_sequence = match previous {
        Some(previous) => tx
            .query_row(
                "SELECT seq FROM event WHERE id=?1",
                [previous.as_str()],
                |row| row.get::<_, i64>(0),
            )?
            .checked_add(1)
            .filter(|sequence| *sequence > 0)
            .ok_or(InboxError::PendingBound("native mail stop sequence"))?,
        None => 0,
    };
    state.held = true;
    state.human_resumed = false;
    let event: EventId = format!("evt_native_pause_{}_{}", session.as_str(), pause_sequence)
        .parse()
        .map_err(|_| InboxError::PendingBound("native mail pause identity"))?;
    append(tx, held, session, &event, &state, created_ms)
}

/// Lift a stop's hold for the user who has just settled a question, as a prompt
/// of theirs would. `record` names what they settled.
pub(super) fn release_for_answer(
    tx: &GovernedTransaction<'_>,
    held: &HeldWriters,
    session: &SessionId,
    record: &MessageId,
    created_ms: i64,
) -> Result<(), InboxError> {
    let (_, mut state) = latest(tx, session)?;
    if !state.held {
        return Ok(());
    }
    state.held = false;
    state.human_resumed = true;
    let event: EventId = format!("evt_native_resume_{}", record.as_str())
        .parse()
        .map_err(|_| InboxError::PendingBound("native mail resume identity"))?;
    append(tx, held, session, &event, &state, created_ms)
}

/// The input whose user lifted the last stop of `session`, unless a stop or
/// another change came since.
pub(super) fn lifted_by(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<Option<String>, InboxError> {
    let (event, _) = latest(connection, session)?;
    let input = event.as_ref().map(EventId::as_str);
    Ok(input
        .and_then(|event| event.strip_prefix("evt_native_resume_"))
        .map(str::to_owned))
}

pub(super) fn admission_target(
    connection: &rusqlite::Connection,
    session: &SessionId,
    metadata: Option<&Value>,
) -> Result<Option<EventId>, InboxError> {
    let (_, state) = latest(connection, session)?;
    if !state.available()
        || state.binding.as_ref().is_some_and(|binding| {
            metadata
                .and_then(|m| m.get("binding"))
                .and_then(Value::as_str)
                != Some(binding.as_str())
        })
    {
        return Err(InboxError::PendingBound(
            "native mail target is held or superseded",
        ));
    }
    Ok(state.target)
}

impl Inbox {
    /// A genuine human promotion resumes already-held native work at the next
    /// boundary. Other queued inputs retain their ordinary idle-only delivery.
    pub(super) fn resumed_native_queue_within(
        connection: &rusqlite::Connection,
        session: &SessionId,
        input: &PendingInput,
    ) -> Result<bool, InboxError> {
        Ok(input.delivery == DeliveryMode::Queue
            && native_wake_admission(connection, session, input)?.is_some()
            && latest(connection, session)?.1.human_resumed
            && native_wake_held(connection, session, &input.input)?)
    }

    /// Called in the same transaction that promotes a selected human input.
    pub fn resume_native_mail_after_human_within(
        tx: &GovernedTransaction<'_>,
        held: &HeldWriters,
        session: &SessionId,
        input: &PendingInput,
        created_ms: i64,
    ) -> Result<(), InboxError> {
        if input.kind != PromotedInputKind::User
            || input
                .metadata
                .as_ref()
                .and_then(|m| m.get("origin"))
                .and_then(Value::as_str)
                == Some("seat-startup")
        {
            return Ok(());
        }
        let (_, mut state) = latest(tx, session)?;
        if !state.held && (state.human_resumed || !has_held_native_input(tx, session)?) {
            return Ok(());
        }
        state.held = false;
        state.human_resumed = true;
        let event: EventId = format!("evt_native_resume_{}", input.input.as_str())
            .parse()
            .map_err(|_| InboxError::PendingBound("native mail resume identity"))?;
        append(tx, held, session, &event, &state, created_ms)
    }

    /// Canonical provenance is outside caller-controlled metadata. A held or
    /// superseded notice stays pending while unrelated human input can advance.
    pub fn native_mail_input_eligible_within(
        connection: &rusqlite::Connection,
        session: &SessionId,
        input: &PendingInput,
    ) -> Result<bool, InboxError> {
        // A seat's mail wake waits out a stop's hold, however early it was
        // admitted; its user's own input lifts the hold.
        if marks_seat_mail_wake(input) {
            return Ok(!latest(connection, session)?.1.held);
        }
        let Some(data) = native_wake_admission(connection, session, input)? else {
            return Ok(true);
        };
        let (_, state) = latest(connection, session)?;
        if !state.available()
            || (!state.human_resumed && native_wake_held(connection, session, &input.input)?)
        {
            return Ok(false);
        }
        let stamp = data.pointer("/input/nativeMailTarget");
        let expected = state
            .target
            .as_ref()
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null);
        if stamp.unwrap_or(&Value::Null) != &expected {
            return Ok(false);
        }
        if let Some(binding) = state.binding {
            if !binding_matches(connection, session, &binding)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl<S: InboxStore> Inbox<S> {
    /// The current stop generation, not the selected target generation.
    pub fn native_mail_hold(&self, session: &SessionId) -> Result<Option<EventId>, InboxError> {
        let (event, state) = latest(self.store.connection(), session)?;
        Ok(if state.held { event } else { None })
    }

    /// Release a current selected target without admitting or promoting input.
    /// The stop check and append serialize with interruption and revocation.
    pub fn resume_native_mail_target(
        &mut self,
        request: NativeMailResume<'_>,
    ) -> Result<(), InboxError> {
        let held = self.store.held_writers();
        let tx = self.store.governed_transaction()?;
        let (previous, mut state) = latest(&tx, request.session)?;
        if !state.held
            || previous.as_ref() != Some(request.hold)
            || state.target.as_ref() != Some(request.target)
            || state.binding.as_deref() != Some(request.binding)
            || !binding_matches(&tx, request.session, request.binding)?
        {
            return Err(InboxError::PendingBound(
                "native mail stop or target is superseded",
            ));
        }
        state.held = false;
        state.human_resumed = true;
        append(
            &tx,
            &held,
            request.session,
            request.event,
            &state,
            request.created_ms,
        )?;
        tx.commit()?.discard();
        Ok(())
    }

    /// Current canonical external notice target; a pause is not a revocation.
    pub fn native_notice_target(
        &self,
        session: &SessionId,
    ) -> Result<Option<(EventId, String, bool)>, InboxError> {
        notice_target(self.store.connection(), session)
    }

    /// One registry transition revokes old targets and establishes the new
    /// binding atomically. Human input can clear a pause, never a revocation.
    pub fn select_native_mail_target(
        &mut self,
        session: &SessionId,
        superseded: &[SessionId],
        binding: &str,
        event: &EventId,
        created_ms: i64,
    ) -> Result<(), InboxError> {
        if binding.len() != 64
            || !binding.bytes().all(|c| c.is_ascii_hexdigit())
            || session.as_str().len() > 512
            || event.as_str().len() > 512
        {
            return Err(InboxError::PendingBound("native mail target coordinates"));
        }
        if superseded.len() > 64 || superseded.iter().any(|id| id.as_str().len() > 512) {
            return Err(InboxError::PendingBound("native mail target count"));
        }
        let held = self.store.held_writers();
        let tx = self.store.governed_transaction()?;
        if !binding_matches(&tx, session, binding)? {
            return Err(InboxError::PendingBound(
                "native mail target binding changed",
            ));
        }
        for old in superseded {
            if old == session {
                continue;
            }
            let (_, mut state) = latest(&tx, old)?;
            state.held = true;
            state.human_resumed = false;
            // Keep a distinct revoked generation even for a legacy owner.
            state.target = Some(event.clone());
            state.binding = None;
            let revoked = revocation(old, event)?;
            append(&tx, &held, old, &revoked, &state, created_ms)?;
        }
        let (_, mut state) = latest(&tx, session)?;
        state.target = Some(event.clone());
        state.binding = Some(binding.to_owned());
        append(&tx, &held, session, event, &state, created_ms)?;
        tx.commit()?.discard();
        Ok(())
    }

    /// Revoke the old generation before changing capability or binding custody.
    pub fn revoke_native_mail_target(
        &mut self,
        session: &SessionId,
        event: &EventId,
        created_ms: i64,
    ) -> Result<(), InboxError> {
        let held = self.store.held_writers();
        let tx = self.store.governed_transaction()?;
        let (_, mut state) = latest(&tx, session)?;
        state.target = Some(event.clone());
        state.human_resumed = false;
        state.binding = None;
        append(&tx, &held, session, event, &state, created_ms)?;
        tx.commit()?.discard();
        Ok(())
    }

    #[cfg(test)]
    pub fn native_mail_wakes_available(&self, session: &SessionId) -> Result<bool, InboxError> {
        Ok(latest(self.store.connection(), session)?.1.available())
    }
}

fn has_held_native_input(
    connection: &rusqlite::Connection,
    session: &SessionId,
) -> Result<bool, InboxError> {
    for pending in Inbox::pending_inputs_within(connection, session)? {
        if pending.kind == PromotedInputKind::Synthetic
            && native_wake_held(connection, session, &pending.input)?
            && native_wake_admission(connection, session, &pending)?.is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

// The aggregate key is indexed independently of admission type.
pub(super) const NATIVE_WAKE_ADMISSION: &str =
    "SELECT CASE WHEN length(CAST(data AS BLOB))<=4194304 THEN data END
         FROM event WHERE aggregate_family='session' AND aggregate_id=?1
           AND seq=?2 AND type='session.input.admitted.1'";

pub(super) fn native_wake_admission(
    connection: &rusqlite::Connection,
    session: &SessionId,
    input: &PendingInput,
) -> Result<Option<Value>, InboxError> {
    if input.kind != PromotedInputKind::Synthetic {
        return Ok(None);
    }
    let sequence = i64::try_from(input.seq)
        .map_err(|_| InboxError::PendingBound("native mail input sequence"))?;
    let raw: String = connection.query_row(
        NATIVE_WAKE_ADMISSION,
        rusqlite::params![session.as_str(), sequence],
        |r| r.get(0),
    )?;
    let data: Value = serde_json::from_str(&raw)
        .map_err(|_| InboxError::PendingBound("native mail admission encoding"))?;
    Ok((data.pointer("/input/nativeMailWake") == Some(&Value::Bool(true))).then_some(data))
}

pub(super) fn native_hold_id(input: &MessageId) -> Result<EventId, InboxError> {
    if input.as_str().len() > 512 {
        return Err(InboxError::PendingBound("native wake hold identity"));
    }
    // Input IDs are globally unique. A reserved deterministic event ID gives
    // bounded exact-key recovery without a second table or history scan.
    format!("evt_native_wake_hold_{}", input.as_str())
        .parse()
        .map_err(|_| InboxError::PendingBound("native wake hold identity"))
}

pub(super) fn native_wake_held(
    connection: &rusqlite::Connection,
    session: &SessionId,
    input: &MessageId,
) -> Result<bool, InboxError> {
    let event = native_hold_id(input)?;
    let record: Option<(String, String, String, String)> = connection
        .query_row(
            "SELECT aggregate_family, aggregate_id, type,
                CASE WHEN length(CAST(data AS BLOB))<=4096 THEN data END
         FROM event WHERE id=?1",
            [event.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((family, owner, kind, raw)) = record else {
        return Ok(false);
    };
    let data: Value = serde_json::from_str(&raw)
        .map_err(|_| InboxError::PendingBound("native wake hold provenance"))?;
    if family != "session"
        || owner != session.as_str()
        || kind != "session.input.native-wake-held.1"
        || data != json!({"sessionID":session.as_str(),"inputID":input.as_str()})
    {
        return Err(InboxError::Corruption {
            input: input.clone(),
            reason: "native wake hold coordinates disagree".into(),
        });
    }
    Ok(true)
}

/// Whether `input` is a seat's mail wake.
fn marks_seat_mail_wake(input: &PendingInput) -> bool {
    input.kind == PromotedInputKind::Synthetic
        && input
            .metadata
            .as_ref()
            .is_some_and(|metadata| metadata.get(SEAT_MAIL_WAKE).is_some())
}
