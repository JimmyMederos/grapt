//! A seat finds its bound Sessions however many other bindings sort first,
//! and its mail wakes wait out a stop's hold and are never driven twice.
use grapt_session::inbox::{
    Inbox, InboxError, PromoteScope, SeatMailWake, SyntheticAdmitRequest, SEAT_MAIL_WAKE,
};
use grapt_store::{AggregateId, EventStore};
use grapt_types::{DeliveryMode, EventId, MessageId, SessionId};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn a_seat_finds_its_sessions_behind_more_than_a_bound_of_other_bindings() -> TestResult {
    let mut store = EventStore::open_in_memory()?;
    // The instruction owner is outside this crate. Supply its exact read seam.
    let tx = store.governed_transaction()?;
    tx.execute_batch(
        "CREATE TABLE instruction_entry(session_id TEXT,key TEXT,value TEXT,removed INTEGER);",
    )?;
    let bind = |session: &str, agent: &str, scope: &str| {
        let identity =
            serde_json::json!({"scope":scope,"project_id":"prj_fixture","agent_id":agent});
        tx.execute(
            "INSERT INTO instruction_entry VALUES(?1,'stateengine-identity',?2,0)",
            [session, identity.to_string().as_str()],
        )
    };
    for other in 0..70 {
        bind(&format!("ses_a{other:03}"), "ag_other", "project")?;
    }
    bind("ses_b_incognito", "ag_fixture", "incognito")?;
    bind("ses_c_seat", "ag_fixture", "project")?;
    bind("ses_d_seat", "ag_fixture", "project")?;
    tx.commit()?.discard();
    let inbox = Inbox::new(store)?;
    let found = inbox.seat_bound_sessions("prj_fixture", "ag_fixture", 64)?;
    let found: Vec<&str> = found.iter().map(|session| session.as_str()).collect();
    assert_eq!(found, ["ses_c_seat", "ses_d_seat"]);
    // One past the bound shows that more exist.
    assert_eq!(
        inbox
            .seat_bound_sessions("prj_fixture", "ag_other", 64)?
            .len(),
        65
    );
    Ok(())
}

#[test]
fn a_held_session_promotes_no_mail_wake_and_a_taken_one_is_not_driven_again() -> TestResult {
    let (held, free): (SessionId, SessionId) = ("ses_held".parse()?, "ses_free".parse()?);
    let mut store = EventStore::open_in_memory()?;
    for session in [&held, &free] {
        store.elect_writer(&AggregateId::Session(session.clone()))?;
    }
    let mut inbox = Inbox::new(store)?;
    let metadata = serde_json::json!({ SEAT_MAIL_WAKE: "ev_one" });
    let ids = (0..16)
        .map(|n| format!("evt_seat_{n}").parse())
        .collect::<Result<Vec<EventId>, _>>()?;
    let spare: EventId = "evt_seat_spare".parse()?;
    let mut ids = ids.into_iter();
    let mut mint = || ids.next().unwrap_or_else(|| spare.clone());
    let admit = |inbox: &mut Inbox, session: &SessionId, event: EventId| {
        let input: MessageId = format!("msg_wake_{}", session.as_str()).parse()?;
        let outcome = inbox.admit_seat_mail_wake(SyntheticAdmitRequest {
            event_id: &event,
            session,
            input: &input,
            text: "read your mail",
            description: None,
            metadata: Some(&metadata),
            delivery: DeliveryMode::Steer,
            resume: true,
            created_ms: 1,
        });
        Ok::<_, Box<dyn std::error::Error>>((outcome, input))
    };
    // A stop commits after the wake was admitted: it must not promote.
    let (admitted, _) = admit(&mut inbox, &held, mint())?;
    assert!(matches!(admitted?, SeatMailWake::Admitted(_)));
    inbox.hold_native_mail_wakes(&held, 2)?;
    assert!(inbox
        .promote(&held, PromoteScope::Steer, &mut mint, 3)?
        .is_empty());
    // Held, it waits for its user: nothing is pending to retry.
    assert_eq!(inbox.pending_seat_mail_wake(&held)?, None);
    let (refused, _) = admit(&mut inbox, &held, mint())?;
    assert!(matches!(refused, Err(InboxError::NativeWakeHeld)));
    // Once taken, the same wake is settled, not driven again.
    let (admitted, input) = admit(&mut inbox, &free, mint())?;
    assert!(matches!(admitted?, SeatMailWake::Admitted(_)));
    assert_eq!(
        inbox
            .promote(&free, PromoteScope::Steer, &mut mint, 4)?
            .len(),
        1
    );
    let (replayed, _) = admit(&mut inbox, &free, mint())?;
    assert_eq!(replayed?, SeatMailWake::Settled);
    assert!(inbox.seat_mail_wake_promoted(&free, &input)?);
    Ok(())
}
