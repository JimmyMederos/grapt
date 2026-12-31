//! The record a finished background command leaves its Session, and the one
//! turn that record may start.

use super::*;

/// The `kind` in the metadata of a finished command's record.
pub const SHELL_RECORD: &str = "shell_record";

fn is_shell_record(input: &PendingInput) -> bool {
    let metadata = input.metadata.as_ref();
    metadata.is_some_and(|metadata| metadata["kind"] == SHELL_RECORD)
}

/// Whether `input` is a record that joins the turn a queued prompt opens.
fn joins(input: &PendingInput) -> bool {
    is_shell_record(input) || super::question_identity::is_record(&input.input)
}

/// Steers first, then the queue. At an idle boundary a command's record comes
/// last: it joins the turn a queued input opens.
pub(super) fn promotion_order(input: &PendingInput, scope: PromoteScope) -> (bool, bool, u64) {
    let joins = scope == PromoteScope::InputAtIdle && is_shell_record(input);
    (joins, input.delivery != DeliveryMode::Steer, input.seq)
}

/// Whether the record of a finished background command starts a turn now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellWake {
    /// A turn was given the record, a wake was admitted for it, or the last
    /// run failed or was interrupted: the record waits for the user, if at all.
    Settled,
    /// A run or a prompt comes first, and reads the record.
    Waits,
    /// The Session is idle on it.
    Due,
}

/// `?2` is the record and `?3` the event of its one wake. A prompt not taken
/// yet, or taken but not running yet, is somebody's turn: it must not be
/// joined by a wake that carries an earlier turn's limits.
const STANDING: &str = "WITH last_run AS (SELECT seq, type FROM event
         WHERE aggregate_family = 'session' AND aggregate_id = ?1
           AND type IN ('session.execution.started.1', 'session.execution.succeeded.1',
               'session.execution.failed.1', 'session.execution.interrupted.1')
         ORDER BY seq DESC LIMIT 1)
     SELECT EXISTS(SELECT 1 FROM session_pending WHERE session_id = ?1 AND id = ?2)
         AND NOT EXISTS(SELECT 1 FROM event WHERE id = ?3),
       EXISTS(SELECT 1 FROM session_pending WHERE session_id = ?1 AND input_type = 'user')
         OR EXISTS(SELECT 1 FROM session_message WHERE session_id = ?1 AND type = 'user'
             AND seq > COALESCE((SELECT seq FROM last_run), 0)),
       (SELECT type FROM last_run)";

fn wake_event(record: &MessageId) -> Result<EventId, InboxError> {
    format!("evt_shell_wake_{}", record.as_str())
        .parse()
        .map_err(|_| InboxError::PendingBound("shell wake identity"))
}

fn standing(
    connection: &rusqlite::Connection,
    session: &SessionId,
    record: &MessageId,
) -> Result<ShellWake, InboxError> {
    let event = wake_event(record)?;
    let (unread, prompted, last): (bool, bool, Option<String>) = connection.query_row(
        STANDING,
        rusqlite::params![session.as_str(), record.as_str(), event.as_str()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(match last.as_deref() {
        _ if !unread => ShellWake::Settled,
        Some("session.execution.started.1") => ShellWake::Waits,
        _ if prompted => ShellWake::Waits,
        Some("session.execution.succeeded.1") => ShellWake::Due,
        Some(_) | None => ShellWake::Settled,
    })
}

impl<S: InboxStore> Inbox<S> {
    /// Whether an input is queued behind nothing but such records. It opens
    /// the turn then, under its own limits, and the records join it.
    pub fn queued_behind_shell_records(&self, session: &SessionId) -> Result<bool, InboxError> {
        let pending = Inbox::pending_inputs_within(self.store.connection(), session)?;
        let (steers, queued): (Vec<_>, Vec<_>) = pending
            .iter()
            .partition(|input| input.delivery == DeliveryMode::Steer);
        Ok(!queued.is_empty() && steers.into_iter().all(joins))
    }

    /// Whether `record`, admitted for a finished background command, starts a
    /// turn of `session` now.
    pub fn shell_wake(
        &self,
        session: &SessionId,
        record: &MessageId,
    ) -> Result<ShellWake, InboxError> {
        standing(self.store.connection(), session, record)
    }

    /// Admit `request` as the one wake `record` may cause, under an event id
    /// of its own. `None` when it is not due any more: a turn was given the
    /// record, a prompt came first, however late, or a wake was admitted
    /// already, whatever its turn became. A stop holding the Session refuses
    /// it ([`InboxError::NativeWakeHeld`]).
    pub fn admit_shell_wake(
        &mut self,
        request: SyntheticAdmitRequest<'_>,
        record: &MessageId,
    ) -> Result<Option<AdmitOutcome>, InboxError> {
        let event_id = wake_event(record)?;
        let held = self.store.held_writers();
        let tx = self.store.governed_transaction()?;
        if super::native_mail_state::held(&tx, request.session)? {
            return Err(InboxError::NativeWakeHeld);
        }
        if standing(&tx, request.session, record)? != ShellWake::Due {
            return Ok(None);
        }
        let request = SyntheticAdmitRequest {
            event_id: &event_id,
            ..request
        };
        let outcome = Inbox::admit_synthetic_within(&tx, &held, &request)?;
        tx.commit()?.discard();
        Ok(Some(outcome))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::{begin, settle, Outcome};
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn seeded(
        session: &SessionId,
        authorities: &grapt_types::DeterministicAuthorities<'_>,
    ) -> Result<Inbox, Box<dyn std::error::Error>> {
        let project = grapt_types::ProjectId::new("prj_shell").ok_or("project")?;
        let seed =
            crate::SessionSeed::new(project, "/", "shell")?.with_requested_id(session.clone())?;
        let mut store = EventStore::open_in_memory()?;
        crate::create_session(&mut store, authorities, &seed, &mut [])?;
        Ok(Inbox::new(store)?)
    }

    #[test]
    fn a_finished_command_wakes_an_idle_session_once_and_never_through_a_stop() -> TestResult {
        let session: SessionId = "ses_shell_wake".parse()?;
        let (clock, ids) = (grapt_store::SystemClock, grapt_store::OsRandomIds::seed()?);
        let authorities = grapt_types::DeterministicAuthorities::new(&clock, &ids);
        let mut inbox = seeded(&session, &authorities)?;
        let run = |inbox: &mut Inbox, name: &str, outcome: Option<Outcome>| -> TestResult {
            let run = grapt_types::ExecutionId::new(format!("exe_{name}")).ok_or("execution")?;
            match outcome {
                None => begin(inbox.store_mut(), &authorities, &session, &run)?,
                Some(end) => settle(inbox.store_mut(), &authorities, &session, &run, end)?,
            };
            Ok(())
        };
        let record =
            |inbox: &mut Inbox, name: &str| -> Result<MessageId, Box<dyn std::error::Error>> {
                let input: MessageId = format!("msg_shell_result_{name}").parse()?;
                let event: EventId = format!("evt_record_{name}").parse()?;
                inbox.admit_synthetic(SyntheticAdmitRequest {
                    event_id: &event,
                    session: &session,
                    input: &input,
                    text: "exited with code 0",
                    description: None,
                    metadata: Some(&serde_json::json!({"kind":SHELL_RECORD})),
                    delivery: DeliveryMode::Steer,
                    resume: false,
                    created_ms: 1,
                })?;
                Ok(input)
            };
        let unused: EventId = "evt_unused".parse()?;
        let wake = |inbox: &mut Inbox,
                    name: &str,
                    record: &MessageId|
         -> Result<bool, Box<dyn std::error::Error>> {
            let input: MessageId = format!("msg_shell_wake_{name}").parse()?;
            let request = SyntheticAdmitRequest {
                event_id: &unused,
                session: &session,
                input: &input,
                text: "read the record",
                description: None,
                metadata: None,
                delivery: DeliveryMode::Steer,
                resume: true,
                created_ms: 2,
            };
            Ok(inbox.admit_shell_wake(request, record)?.is_some())
        };
        run(&mut inbox, "first", None)?;
        let done = record(&mut inbox, "done")?;
        assert_eq!(inbox.shell_wake(&session, &done)?, ShellWake::Waits);
        assert!(!wake(&mut inbox, "done", &done)?);
        for (end, standing) in [
            (Outcome::Failed, ShellWake::Settled),
            (Outcome::Interrupted, ShellWake::Settled),
            (Outcome::Succeeded, ShellWake::Due),
        ] {
            let name = format!("{end:?}");
            run(&mut inbox, &name, None)?;
            run(&mut inbox, &name, Some(end))?;
            assert_eq!(inbox.shell_wake(&session, &done)?, standing);
        }
        // A prompt that came first keeps the Session: queued, then taken.
        inbox.admit(AdmitRequest {
            event_id: &"evt_prompt".parse()?,
            session: &session,
            input: &"msg_prompt".parse()?,
            text: "something new",
            delivery: DeliveryMode::Queue,
            resume: true,
            created_ms: 3,
        })?;
        assert_eq!(inbox.shell_wake(&session, &done)?, ShellWake::Waits);
        assert!(!wake(&mut inbox, "done", &done)?);
        assert!(inbox.queued_behind_shell_records(&session)?);
        let mut taken = 0;
        let mut event = || {
            taken += 1;
            let minted = format!("evt_taken_{taken}").parse();
            minted.unwrap_or_else(|_| unused.clone())
        };
        // It opens the turn, and the record joins it.
        for expected in ["msg_prompt", done.as_str()] {
            let next = inbox.promote_next(&session, PromoteScope::InputAtIdle, &mut event, 4)?;
            assert_eq!(next.ok_or("nothing promoted")?.input.as_str(), expected);
        }
        // The prompt's turn was given the record with it.
        assert_eq!(inbox.shell_wake(&session, &done)?, ShellWake::Settled);
        run(&mut inbox, "prompt", None)?;
        run(&mut inbox, "prompt", Some(Outcome::Succeeded))?;
        let late = record(&mut inbox, "late")?;
        assert!(wake(&mut inbox, "late", &late)?);
        assert_eq!(inbox.shell_wake(&session, &late)?, ShellWake::Settled);
        assert!(!wake(&mut inbox, "again", &late)?);
        let stopped = record(&mut inbox, "stopped")?;
        inbox.hold_native_mail_wakes(&session, 5)?;
        let held = wake(&mut inbox, "stopped", &stopped);
        assert!(held
            .is_err_and(|error| matches!(error.downcast_ref(), Some(InboxError::NativeWakeHeld))));
        Ok(())
    }
}
