//! A queued input its sender cancelled leaves the inbox without ever running.
use grapt_session::inbox::{
    AdmitOutcome, AdmitRequest, Inbox, InboxError, InboxEvent, InboxFold, InboxProjector,
    PromoteScope, WakeDisposition, Withdrawal,
};
use grapt_store::{AggregateId, AppendInput, EventStore};
use grapt_types::{DeliveryMode, EventId, EventVersion, MessageId, SessionId};
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[test]
fn a_withdrawn_input_never_promotes_and_a_promoted_one_cannot_be_withdrawn() -> Result {
    let session: SessionId = "ses_withdrawal".parse()?;
    let cancelled: MessageId = "msg_withdrawal_cancelled".parse()?;
    let kept: MessageId = "msg_withdrawal_kept".parse()?;
    let mut store = EventStore::open_in_memory()?;
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    let mut inbox = Inbox::new(store)?;
    for (event, input, text) in [
        ("evt_withdrawal_cancelled", &cancelled, "CANCELLED_WORK"),
        ("evt_withdrawal_kept", &kept, "KEPT_WORK"),
    ] {
        let event: EventId = event.parse()?;
        inbox.admit(AdmitRequest {
            event_id: &event,
            session: &session,
            input,
            text,
            delivery: DeliveryMode::Steer,
            resume: false,
            created_ms: 1,
        })?;
    }
    let other: SessionId = "ses_withdrawal_other".parse()?;
    assert_eq!(
        inbox.withdraw_pending_user(&other, &cancelled, 2)?,
        Withdrawal::Unknown,
        "another Session's stop names nothing of this one"
    );
    assert_eq!(
        inbox.withdraw_pending_user(&session, &cancelled, 2)?,
        Withdrawal::Withdrawn
    );
    assert_eq!(
        inbox.withdraw_pending_user(&session, &cancelled, 3)?,
        Withdrawal::AlreadyWithdrawn,
        "a repeated stop finds the withdrawal it already made"
    );
    assert_eq!(
        inbox.withdraw_pending_user(&other, &cancelled, 3)?,
        Withdrawal::Unknown,
        "a withdrawal belongs to its own Session"
    );
    let unknown: MessageId = "msg_withdrawal_unknown".parse()?;
    assert_eq!(
        inbox.withdraw_pending_user(&session, &unknown, 3)?,
        Withdrawal::Barred,
        "an id admitted nowhere is barred before its admission arrives"
    );
    assert_eq!(
        inbox.withdraw_pending_user(&session, &unknown, 3)?,
        Withdrawal::AlreadyWithdrawn,
        "a repeated stop finds the bar it already made"
    );
    let pending = inbox.pending_inputs(&session)?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].input, kept);

    let promoted: EventId = "evt_withdrawal_promoted".parse()?;
    inbox.promote_next(
        &session,
        PromoteScope::InputAtIdle,
        &mut || promoted.clone(),
        4,
    )?;
    let rows = inbox.promoted_messages(&session, 10)?;
    assert_eq!(rows.len(), 1, "only the kept input reaches history");
    let seq = inbox
        .promoted_cursor(&session, &kept)?
        .ok_or("the kept input has no promotion")?;
    assert_eq!(
        inbox.withdraw_pending_user(&session, &kept, 5)?,
        Withdrawal::Promoted { seq },
        "a promoted input is the run's, not the queue's, and names its promotion"
    );
    assert!(inbox.pending_inputs(&session)?.is_empty());
    Ok(())
}

#[test]
fn an_exact_retry_of_a_withdrawn_input_settles_without_running() -> Result {
    let session: SessionId = "ses_withdrawal_retry".parse()?;
    let input: MessageId = "msg_withdrawal_retry".parse()?;
    let mut store = EventStore::open_in_memory()?;
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    let mut inbox = Inbox::new(store)?;
    let admit = |inbox: &mut Inbox, event: &str, resume| -> Result<AdmitOutcome> {
        let event: EventId = event.parse()?;
        Ok(inbox.admit(AdmitRequest {
            event_id: &event,
            session: &session,
            input: &input,
            text: "RETRIED_WORK",
            delivery: DeliveryMode::Steer,
            resume,
            created_ms: 1,
        })?)
    };
    admit(&mut inbox, "evt_withdrawal_retry_first", false)?;
    assert_eq!(
        inbox.withdraw_pending_user(&session, &input, 2)?,
        Withdrawal::Withdrawn
    );
    assert_eq!(
        admit(&mut inbox, "evt_withdrawal_retry_again", true)?,
        AdmitOutcome::Reconciled {
            wake: WakeDisposition::Settled
        },
        "an exact retry of a withdrawn input is settled, not corrupt, and wakes nothing"
    );
    assert!(inbox.pending_inputs(&session)?.is_empty());
    let promoted: EventId = "evt_withdrawal_retry_promoted".parse()?;
    inbox.promote_next(
        &session,
        PromoteScope::InputAtIdle,
        &mut || promoted.clone(),
        3,
    )?;
    assert!(
        inbox.promoted_messages(&session, 10)?.is_empty(),
        "the retried input never reaches history"
    );
    Ok(())
}

#[test]
fn the_fold_drops_a_withdrawn_input_from_pending() -> Result {
    let data = serde_json::json!({"sessionID":"ses_fold","inputID":"msg_fold"});
    let admitted = serde_json::json!({
        "sessionID":"ses_fold", "inputID":"msg_fold",
        "input":{"type":"user","data":{"text":"x"},"delivery":"steer"}
    });
    let mut fold = InboxFold::default();
    let Some(admission) = InboxEvent::decode("session.input.admitted", 1, &admitted)? else {
        return Err("admission did not decode".into());
    };
    fold.apply(admission, 1);
    let Some(withdrawal) = InboxEvent::decode("session.input.withdrawn", 1, &data)? else {
        return Err("withdrawal did not decode".into());
    };
    fold.apply(withdrawal.clone(), 2);
    assert!(fold.pending.is_empty());
    assert!(fold.violations.is_empty(), "{:?}", fold.violations);
    fold.apply(withdrawal, 3);
    assert_eq!(
        fold.violations.len(),
        1,
        "a second withdrawal is a violation"
    );
    Ok(())
}

/// A cancel's stop can reach the service before the prompt it cancels: the
/// prompt's request was still in transit. The stop bars the client's own id,
/// so the prompt, admitted late, never queues and never runs.
#[test]
fn a_prompt_admitted_after_its_stop_never_queues_or_runs() -> Result {
    let session: SessionId = "ses_withdrawal_delayed".parse()?;
    let delayed: MessageId = "msg_withdrawal_delayed".parse()?;
    let mut store = EventStore::open_in_memory()?;
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    let mut inbox = Inbox::new(store)?;
    assert_eq!(
        inbox.withdraw_pending_user(&session, &delayed, 1)?,
        Withdrawal::Barred
    );
    let event: EventId = "evt_withdrawal_delayed".parse()?;
    let late = inbox.admit(AdmitRequest {
        event_id: &event,
        session: &session,
        input: &delayed,
        text: "DELAYED_WORK",
        delivery: DeliveryMode::Steer,
        resume: true,
        created_ms: 2,
    });
    assert!(
        matches!(late, Err(InboxError::WithdrawnBeforeAdmission { ref input }) if input == &delayed),
        "a late admission of a stopped id must be refused: {late:?}"
    );
    assert!(inbox.pending_inputs(&session)?.is_empty());
    let promoted: EventId = "evt_withdrawal_delayed_promoted".parse()?;
    inbox.promote_next(
        &session,
        PromoteScope::InputAtIdle,
        &mut || promoted.clone(),
        3,
    )?;
    assert!(
        inbox.promoted_messages(&session, 10)?.is_empty(),
        "the delayed prompt never reaches history"
    );
    // Another Session never admitted it either: the bar is this Session's.
    let other: SessionId = "ses_withdrawal_delayed_other".parse()?;
    inbox
        .store_mut()
        .elect_writer(&AggregateId::Session(other.clone()))?;
    let elsewhere: EventId = "evt_withdrawal_delayed_elsewhere".parse()?;
    assert!(matches!(
        inbox.admit(AdmitRequest {
            event_id: &elsewhere,
            session: &other,
            input: &delayed,
            text: "DELAYED_WORK",
            delivery: DeliveryMode::Steer,
            resume: false,
            created_ms: 4,
        })?,
        AdmitOutcome::Admitted { .. }
    ));
    Ok(())
}

/// Two withdrawals whose Session and input ids differ only in where they
/// split at an underscore are distinct facts: each bars its own input, and
/// neither is mistaken for the other.
#[test]
fn withdrawals_that_split_their_ids_differently_never_collide() -> Result {
    let (short, long): (SessionId, SessionId) = ("ses_a".parse()?, "ses_a_msg_b".parse()?);
    let (late, early): (MessageId, MessageId) = ("msg_b_msg_c".parse()?, "msg_c".parse()?);
    let mut store = EventStore::open_in_memory()?;
    for session in [&short, &long] {
        store.elect_writer(&AggregateId::Session(session.clone()))?;
    }
    let mut inbox = Inbox::new(store)?;
    for (session, input) in [(&short, &late), (&long, &early)] {
        assert_eq!(
            inbox.withdraw_pending_user(session, input, 1)?,
            Withdrawal::Barred,
            "{} bars {} on its own fact",
            session.as_str(),
            input.as_str()
        );
    }
    for (session, input) in [(&short, &late), (&long, &early)] {
        assert_eq!(
            inbox.withdraw_pending_user(session, input, 2)?,
            Withdrawal::AlreadyWithdrawn,
            "{} finds its own bar of {}",
            session.as_str(),
            input.as_str()
        );
    }
    for (session, input) in [(&short, &early), (&long, &late)] {
        assert_eq!(
            inbox.withdraw_pending_user(session, input, 3)?,
            Withdrawal::Barred,
            "{} never finds another pair's bar of {}",
            session.as_str(),
            input.as_str()
        );
    }
    Ok(())
}

/// Appends one `session.input.withdrawn` fact under the id a withdrawal of
/// `input` from `session` would use, carrying `data` as its payload.
fn forge_withdrawal(
    inbox: &mut Inbox,
    session: &SessionId,
    input: &MessageId,
    data: &serde_json::Value,
) -> Result {
    let id: EventId = format!(
        "evt_input_withdrawn_{}_{}_{}",
        session.as_str().len(),
        session.as_str(),
        input.as_str()
    )
    .parse()?;
    let aggregate = AggregateId::Session(session.clone());
    let held = inbox.store().held_writers();
    let tx = inbox.store_mut().governed_transaction()?;
    EventStore::append_within(
        &tx,
        AppendInput {
            id: &id,
            aggregate: aggregate.clone(),
            writer: held.token(&aggregate)?,
            kind_name: "session.input.withdrawn",
            version: EventVersion::new(1).ok_or("version")?,
            created_ms: 1,
            data,
        },
        &mut [&mut InboxProjector],
    )?;
    tx.commit()?.discard();
    Ok(())
}

/// A withdrawal row is trusted only when its payload names exactly the
/// Session and input it settles: a mismatched one is corruption, and never
/// settles a stop or bars an admission.
#[test]
fn a_withdrawal_whose_payload_names_another_session_or_input_is_corruption() -> Result {
    let session: SessionId = "ses_withdrawal_forged".parse()?;
    let mut store = EventStore::open_in_memory()?;
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    let mut inbox = Inbox::new(store)?;
    for (input, data) in [
        (
            "msg_forged_input",
            serde_json::json!({"sessionID": session.as_str(), "inputID": "msg_someone_else"}),
        ),
        (
            "msg_forged_session",
            serde_json::json!({"sessionID": "ses_someone_else", "inputID": "msg_forged_session"}),
        ),
    ] {
        let input: MessageId = input.parse()?;
        forge_withdrawal(&mut inbox, &session, &input, &data)?;
        let stopped = inbox.withdraw_pending_user(&session, &input, 2);
        assert!(
            matches!(stopped, Err(InboxError::Corruption { input: ref named, .. }) if named == &input),
            "a mismatched withdrawal settled a stop: {stopped:?}"
        );
        let event: EventId = format!("evt_forged_admit_{}", input.as_str()).parse()?;
        let admitted = inbox.admit(AdmitRequest {
            event_id: &event,
            session: &session,
            input: &input,
            text: "FORGED",
            delivery: DeliveryMode::Steer,
            resume: false,
            created_ms: 3,
        });
        assert!(
            matches!(admitted, Err(InboxError::Corruption { .. })),
            "a mismatched withdrawal barred or admitted silently: {admitted:?}"
        );
    }
    Ok(())
}

#[test]
fn the_fold_keeps_a_bar_and_flags_an_admission_after_it() -> Result {
    let data = serde_json::json!({"sessionID":"ses_fold_bar","inputID":"msg_fold_bar"});
    let admitted = serde_json::json!({
        "sessionID":"ses_fold_bar", "inputID":"msg_fold_bar",
        "input":{"type":"user","data":{"text":"x"},"delivery":"steer"}
    });
    let mut fold = InboxFold::default();
    let Some(withdrawal) = InboxEvent::decode("session.input.withdrawn", 1, &data)? else {
        return Err("withdrawal did not decode".into());
    };
    fold.apply(withdrawal, 1);
    assert!(
        fold.violations.is_empty(),
        "a bar before admission is legitimate: {:?}",
        fold.violations
    );
    let Some(admission) = InboxEvent::decode("session.input.admitted", 1, &admitted)? else {
        return Err("admission did not decode".into());
    };
    fold.apply(admission, 2);
    assert_eq!(
        fold.violations,
        vec!["msg_fold_bar: admitted after its withdrawal".to_owned()]
    );
    Ok(())
}
