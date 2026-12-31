use grapt_session::inbox::{
    AdmitOutcome, AdmitRequest, Inbox, InboxError, InboxEvent, PromoteScope, PromotedInputKind,
    SyntheticAdmitRequest, Withdrawal,
};
use grapt_store::{AggregateId, AppendInput, EventStore};
use grapt_types::{DeliveryMode, EventId, EventVersion, MessageId, SessionId, TurnOwner};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn request<'a>(
    event: &'a EventId,
    session: &'a SessionId,
    input: &'a MessageId,
    text: &'a str,
    metadata: &'a serde_json::Value,
) -> SyntheticAdmitRequest<'a> {
    SyntheticAdmitRequest {
        event_id: event,
        session,
        input,
        text,
        description: Some("background completion"),
        metadata: Some(metadata),
        delivery: DeliveryMode::Queue,
        resume: false,
        created_ms: 1_789_560_000_000,
    }
}

#[test]
fn authorized_synthetic_is_durable_exact_and_distinct_from_legacy_imports() -> TestResult {
    let session: SessionId = "ses_synthetic_witness".parse()?;
    let input: MessageId = "msg_synthetic_witness".parse()?;
    let mut store = EventStore::open_in_memory()?;
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    let mut inbox = Inbox::new(store)?;
    let metadata = json!({"job":"offline"});
    let event: EventId = "evt_synthetic_witness".parse()?;
    let first = inbox.admit_synthetic(request(&event, &session, &input, "completed", &metadata))?;
    assert!(matches!(first, AdmitOutcome::Admitted { .. }));
    let retry_event: EventId = "evt_synthetic_retry".parse()?;
    assert!(matches!(
        inbox.admit_synthetic(request(
            &retry_event,
            &session,
            &input,
            "completed",
            &metadata
        ))?,
        AdmitOutcome::Reconciled { .. }
    ));
    let conflict_event: EventId = "evt_synthetic_conflict".parse()?;
    assert!(inbox
        .admit_synthetic(request(
            &conflict_event,
            &session,
            &input,
            "different",
            &metadata
        ))
        .is_err());

    let pending = inbox.pending_inputs(&session)?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, PromotedInputKind::Synthetic);
    assert_eq!(
        pending[0].description.as_deref(),
        Some("background completion")
    );
    assert_eq!(pending[0].metadata.as_ref(), Some(&metadata));
    let promotion_event: EventId = "evt_synthetic_promote".parse()?;
    let mut mint = || promotion_event.clone();
    let promoted = inbox.promote(
        &session,
        PromoteScope::InputAtIdle,
        &mut mint,
        1_789_560_000_001,
    )?;
    assert_eq!(promoted.len(), 1);
    let history = inbox.promoted_messages(&session, 8)?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].kind, PromotedInputKind::Synthetic);
    assert_eq!(history[0].text, "completed");
    assert_eq!(history[0].metadata.as_ref(), Some(&metadata));

    let raw: String = inbox.store().connection().query_row(
        "SELECT data FROM event WHERE id = ?1",
        [event.as_str()],
        |row| row.get(0),
    )?;
    let durable: serde_json::Value = serde_json::from_str(&raw)?;
    assert_eq!(durable.pointer("/input/rustAuthorized"), Some(&json!(true)));

    let legacy = InboxEvent::decode(
        "session.input.admitted",
        1,
        &json!({
            "sessionID":session.as_str(),
            "inputID":"msg_legacy_synthetic",
            "input":{"type":"synthetic","delivery":"steer","data":{"text":"legacy"}},
        }),
    )?
    .ok_or("legacy synthetic event")?;
    assert!(matches!(legacy, InboxEvent::LegacySyntheticAdmitted { .. }));
    Ok(())
}

/// Mail and records join the turn a background result opened; a user's input
/// takes it. A record opens a turn itself once the last run has ended.
#[test]
fn a_background_result_owns_and_stops_only_the_turn_it_opened() -> TestResult {
    const ENDED: &str = "ended";
    let session: SessionId = "ses_woken".parse()?;
    let stream = AggregateId::Session(session.clone());
    let mut store = EventStore::open_in_memory()?;
    store.elect_writer(&stream)?;
    let mut inbox = Inbox::new(store)?;
    let (user, wake) = ("msg_user", "msg_shell_wake_1");
    // Each input a run takes, who then owns its approvals, and which of the
    // background results so far still names a turn to stop.
    let steps: [(&str, &str, bool, &[&str]); 12] = [
        ("msg_user", user, false, &[]),
        ("msg_shell_result_0", user, false, &[]),
        (ENDED, "", false, &[]),
        (wake, user, true, &[wake]),
        ("msg_mail", user, true, &[wake]),
        // A second result, or a wake of its own, joins the turn already open.
        ("msg_shell_result_joined", user, true, &[wake]),
        ("msg_agent_result_wake_2", user, true, &[wake]),
        (ENDED, "", false, &[]),
        (
            "msg_shell_result_1",
            user,
            true,
            &[wake, "msg_shell_result_1"],
        ),
        ("msg_mail_2", user, true, &[wake, "msg_shell_result_1"]),
        // Not even a wake takes the turn from the record that opened it.
        (
            "msg_shell_wake_late",
            user,
            true,
            &[wake, "msg_shell_result_1"],
        ),
        ("msg_second", "msg_second", false, &[]),
    ];
    let metadata = json!({});
    let mut results: Vec<&str> = Vec::new();
    for (n, (name, owner, woken, stoppable)) in steps.into_iter().enumerate() {
        let event: EventId = format!("evt_{n}").parse()?;
        if name == ENDED {
            end_run(&mut inbox, &stream, &session, &event)?;
            continue;
        }
        let input: MessageId = name.parse()?;
        if name == user || name == "msg_second" {
            inbox.admit(AdmitRequest {
                event_id: &event,
                session: &session,
                input: &input,
                text: "asked",
                delivery: DeliveryMode::Queue,
                resume: false,
                created_ms: 1,
            })?;
        } else {
            inbox.admit_synthetic(request(&event, &session, &input, "done", &metadata))?;
            let queued = inbox.withdraw_pending_user(&session, &input, 2);
            assert!(!matches!(queued, Ok(Withdrawal::Withdrawn)), "{queued:?}");
            assert_eq!(inbox.pending_inputs(&session)?.len(), 1);
        }
        if name != user && name != "msg_second" {
            results.push(name);
        }
        let mint: EventId = format!("evt_promoted_{n}").parse()?;
        inbox.promote(&session, PromoteScope::InputAtIdle, &mut || mint.clone(), 3)?;
        let owned = TurnOwner {
            input: Some(owner.parse()?),
            woken,
        };
        assert_eq!(inbox.approval_owner(&session, &input)?, owned, "{name}");
        let opener = Inbox::woken_by_within(inbox.store().connection(), &session)?;
        let expected = stoppable.last().filter(|_| woken).map(|id| id.parse());
        assert_eq!(opener, expected.transpose()?, "{name}");
        for result in &results {
            let stop = inbox.withdraw_pending_user(&session, &result.parse()?, 4);
            let names = matches!(stop, Ok(Withdrawal::Promoted { .. }));
            assert_eq!(names, stoppable.contains(result), "{result} after {name}");
        }
    }
    Ok(())
}

/// A client's prompt never takes the identity of a background result, and a
/// stop that comes before one bars nothing: once the result opens its turn, a
/// later stop still names it.
#[test]
fn a_background_identity_is_the_services_and_an_early_stop_never_bars_it() -> TestResult {
    let session: SessionId = "ses_reserved".parse()?;
    let stream = AggregateId::Session(session.clone());
    let mut store = EventStore::open_in_memory()?;
    store.elect_writer(&stream)?;
    let mut inbox = Inbox::new(store)?;
    let metadata = json!({});
    for name in [
        "msg_agent_result_wake_1",
        "msg_shell_wake_1",
        "msg_question_wake_1",
        "msg_delivery_1",
        "msg_shell_result_1",
        "msg_question_result_1",
    ] {
        let input: MessageId = name.parse()?;
        let asked: EventId = format!("evt_asked_{name}").parse()?;
        let refused = inbox.admit(AdmitRequest {
            event_id: &asked,
            session: &session,
            input: &input,
            text: "typed by a client",
            delivery: DeliveryMode::Queue,
            resume: false,
            created_ms: 1,
        });
        assert!(
            matches!(&refused, Err(InboxError::ReservedInput { input: named }) if *named == input),
            "{refused:?}"
        );
        let early = inbox.withdraw_pending_user(&session, &input, 2)?;
        assert_eq!(early, Withdrawal::Unknown, "{name}");
        // Its owner alone admits a question's.
        if name.starts_with("msg_question") {
            continue;
        }
        let event: EventId = format!("evt_{name}").parse()?;
        inbox.admit_synthetic(request(&event, &session, &input, "done", &metadata))?;
        let queued = inbox.withdraw_pending_user(&session, &input, 2)?;
        assert_eq!(queued, Withdrawal::Unknown, "{name}");
        assert_eq!(inbox.pending_inputs(&session)?.len(), 1, "{name}");
        let mint: EventId = format!("evt_promoted_{name}").parse()?;
        inbox.promote(&session, PromoteScope::InputAtIdle, &mut || mint.clone(), 3)?;
        let stop = inbox.withdraw_pending_user(&session, &input, 4)?;
        assert!(
            matches!(stop, Withdrawal::Promoted { .. }),
            "{name}: {stop:?}"
        );
        end_run(
            &mut inbox,
            &stream,
            &session,
            &format!("evt_end_{name}").parse()?,
        )?;
    }
    Ok(())
}

fn end_run(
    inbox: &mut Inbox,
    stream: &AggregateId,
    session: &SessionId,
    event: &EventId,
) -> TestResult {
    let held = inbox.store().held_writers();
    let tx = inbox.store_mut().governed_transaction()?;
    EventStore::append_within(
        &tx,
        AppendInput {
            id: event,
            aggregate: stream.clone(),
            writer: held.token(stream)?,
            kind_name: "session.execution.succeeded",
            version: EventVersion::new(1).ok_or("version")?,
            created_ms: 3,
            data: &json!({"sessionID":session.as_str(),"executionID":"exe_1"}),
        },
        &mut [],
    )?;
    tx.commit()?.discard();
    Ok(())
}
