use super::*;
use crate::inbox::operation_mail::{
    presented_rows_classified, OperationMailBatch, PresentedRowsError,
};
use grapt_store::{AttemptRecordCeiling, ReserveInput, TerminalCoordinates};
use grapt_types::{
    BoundedAttemptId, BoundedSessionId, DurableAttemptReceipt, PhysicalAttemptId,
    RequestSentMarker, ReservedMarker, StepNumber,
};
use std::num::NonZeroU32;

#[path = "mail_presentation/agent_messages.rs"]
mod agent_messages;

#[path = "mail_presentation/never_started.rs"]
mod never_started;

fn mail_store() -> Result<EventStore, Box<dyn std::error::Error>> {
    mail_store_on(EventStore::open_in_memory()?)
}

fn mail_store_on(mut store: EventStore) -> Result<EventStore, Box<dyn std::error::Error>> {
    crate::inbox::Inbox::ensure_tables(store.connection())?;
    service::ensure_schema_on(&store)?;
    for parent in ["ses_mail_parent", "ses_mail_foreign"] {
        store.elect_writer(&AggregateId::Session(ses(parent)))?;
    }
    Ok(store)
}

fn finished_mail(store: &mut EventStore, name: &str, terminal: SubagentTerminal) -> TestResult {
    let admission = admission(
        name,
        &format!("ses_{name}"),
        "ses_mail_parent",
        SubagentMode::Background,
    );
    service::open_on(store, &admission, 10)?;
    service::start_on(store, &op(name), RuntimeGeneration::new(1), 11)?;
    service::settle_on(store, &op(name), &terminal, 12)?;
    Ok(())
}

fn publish_mail(store: &mut EventStore) -> TestResult {
    SubagentService::publish_background_on(
        store,
        &ses("ses_mail_parent"),
        DeliveryLimits::new(64, 1024 * 1024).ok_or("limits")?,
    )?;
    Ok(())
}

fn published_mail(name: &str, output: &str) -> Result<EventStore, Box<dyn std::error::Error>> {
    let mut store = mail_store()?;
    finished_mail(&mut store, name, completed(output)?)?;
    publish_mail(&mut store)?;
    Ok(store)
}

fn mail_batch(
    store: &EventStore,
    session: &str,
    step: u32,
) -> Result<Option<OperationMailBatch>, Box<dyn std::error::Error>> {
    Ok(OperationMailBatch::prepare(
        store,
        &ses(session),
        StepNumber::new(step).ok_or("step")?,
    )?)
}

fn replay_mail(
    store: &EventStore,
    session: &str,
) -> Result<Vec<(u64, String)>, PresentedRowsError> {
    presented_rows_classified(store, &ses(session), None, None, u64::MAX, None)
}

fn capture_mail(
    store: &mut EventStore,
    batch: &OperationMailBatch,
    parent: &str,
    step: u32,
    permit: bool,
    commit: bool,
) -> TestResult {
    let session = ses(parent);
    let writer = store.fencing_token(&AggregateId::Session(session.clone()))?;
    let maximum = NonZeroU32::new(1024 * 1024).ok_or("record ceiling")?;
    let ceiling = AttemptRecordCeiling::new(maximum);
    let attempt = PhysicalAttemptId::new(format!("attempt_mail_{step}")).ok_or("attempt")?;
    let step = StepNumber::new(step).ok_or("step")?;
    let receipt = DurableAttemptReceipt::reserved(
        BoundedAttemptId::new(attempt.clone(), maximum)
            .map_err(|error| format!("attempt identity: {error:?}"))?,
        BoundedSessionId::new(session, maximum)
            .map_err(|error| format!("session identity: {error:?}"))?,
        step,
        grapt_types::AttemptOrdinal::new(1).ok_or("ordinal")?,
        ReservedMarker::new(Timestamp::from_millis(20)),
    );
    let terminal = TerminalCoordinates::new(ev("evt_mail_terminal"), 30);
    let tx = store.governed_transaction()?;
    EventStore::reserve_attempt_receipt_within(
        &tx,
        &ReserveInput {
            receipt: &receipt,
            writer,
            terminal: &terminal,
            ceiling,
        },
    )?;
    if permit {
        EventStore::permit_attempt_send_within(
            &tx,
            &attempt,
            writer,
            ceiling,
            RequestSentMarker::new(Timestamp::from_millis(21)),
        )?;
    }
    batch.capture_within(&tx, &attempt, step, writer, ceiling, 22)?;
    if commit {
        tx.commit()?.discard();
    }
    Ok(())
}

fn pending_mail(store: &EventStore) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(store.connection().query_row(
        "SELECT COUNT(*) FROM session_operation_delivery_pending",
        [],
        |row| row.get(0),
    )?)
}

fn captured_mail(store: &EventStore) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(store.connection().query_row(
        "SELECT COUNT(*) FROM event WHERE type='session.subagent-mail.presented.1'",
        [],
        |row| row.get(0),
    )?)
}

#[test]
fn missing_send_permit_never_captures_or_acknowledges_agent_result() -> TestResult {
    let mut store = published_mail("no_permit", "a retained child result")?;
    let batch = mail_batch(&store, "ses_mail_parent", 1)?.ok_or("missing batch")?;
    assert!(
        capture_mail(&mut store, &batch, "ses_mail_parent", 1, false, true).is_err(),
        "a result was captured without a send permit"
    );
    SubagentService::acknowledge_presented_on(&mut store, &ses("ses_mail_parent"))?;
    assert_eq!(pending_mail(&store)?, 1);
    assert_eq!(captured_mail(&store)?, 0);
    let receipts: i64 =
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM attempt_receipt", [], |row| row.get(0))?;
    assert_eq!(
        receipts, 0,
        "refused capture must roll back its reservation"
    );
    Ok(())
}

#[test]
fn capture_cotransacts_with_permit_and_survives_acknowledgement() -> TestResult {
    let mut store = published_mail("retained", "quoted child output\nnot user speech")?;
    let batch = mail_batch(&store, "ses_mail_parent", 1)?.ok_or("missing batch")?;
    capture_mail(&mut store, &batch, "ses_mail_parent", 1, true, false)?;
    assert_eq!(
        captured_mail(&store)?,
        0,
        "a dropped reservation leaked a mail capture"
    );
    assert_eq!(pending_mail(&store)?, 1);
    capture_mail(&mut store, &batch, "ses_mail_parent", 1, true, true)?;
    let replay = replay_mail(&store, "ses_mail_parent")?;
    assert_eq!(
        replay.iter().map(|(_, text)| text).collect::<Vec<_>>(),
        batch.contents().iter().collect::<Vec<_>>(),
        "restart projection changed request bytes"
    );
    SubagentService::acknowledge_presented_on(&mut store, &ses("ses_mail_parent"))?;
    assert_eq!(pending_mail(&store)?, 0);
    assert_eq!(
        replay_mail(&store, "ses_mail_parent")?,
        replay,
        "capacity release erased the delivered result"
    );
    assert!(replay_mail(&store, "ses_mail_foreign")?.is_empty());
    assert!(mail_batch(&store, "ses_mail_parent", 2)?.is_none());
    Ok(())
}

#[test]
fn another_sessions_permit_cannot_capture_agent_result() -> TestResult {
    let mut store = published_mail("foreign_permit", "private child output")?;
    let batch = mail_batch(&store, "ses_mail_parent", 1)?.ok_or("missing batch")?;
    assert!(capture_mail(&mut store, &batch, "ses_mail_foreign", 1, true, true).is_err());
    assert_eq!(captured_mail(&store)?, 0);
    assert_eq!(pending_mail(&store)?, 1);
    Ok(())
}

#[test]
fn one_step_keeps_the_ninth_result_for_the_next_step() -> TestResult {
    let mut store = mail_store()?;
    for index in 0..9 {
        finished_mail(
            &mut store,
            &format!("bounded_{index}"),
            SubagentTerminal::Failed {
                error: format!("failure {index}"),
            },
        )?;
    }
    publish_mail(&mut store)?;
    publish_mail(&mut store)?;
    let parent = ses("ses_mail_parent");
    let first = StepNumber::new(1).ok_or("step")?;
    let batch = OperationMailBatch::prepare(&store, &parent, first)?.ok_or("missing batch")?;
    assert_eq!(batch.contents().len(), 8);
    capture_mail(&mut store, &batch, "ses_mail_parent", 1, true, true)?;
    SubagentService::acknowledge_presented_on(&mut store, &parent)?;
    assert_eq!(pending_mail(&store)?, 1);
    assert!(OperationMailBatch::prepare(&store, &parent, first)?.is_none());
    let next = OperationMailBatch::prepare(&store, &parent, StepNumber::new(2).ok_or("step")?)?
        .ok_or("ninth result disappeared")?;
    assert_eq!(next.contents().len(), 1);
    capture_mail(&mut store, &next, "ses_mail_parent", 2, true, true)?;
    SubagentService::acknowledge_presented_on(&mut store, &parent)?;
    assert_eq!(pending_mail(&store)?, 0);
    assert_eq!(captured_mail(&store)?, 9);
    Ok(())
}

#[test]
fn an_oversized_result_is_refused_without_consuming_it() -> TestResult {
    let mut store = mail_store()?;
    finished_mail(
        &mut store,
        "too_large",
        SubagentTerminal::Failed {
            error: "\n".repeat(600_000),
        },
    )?;
    publish_mail(&mut store)?;
    assert!(mail_batch(&store, "ses_mail_parent", 1).is_err());
    assert_eq!(captured_mail(&store)?, 0);
    assert_eq!(pending_mail(&store)?, 1);
    Ok(())
}

#[test]
fn generic_append_cannot_fabricate_a_result_presentation() -> TestResult {
    let mut store = published_mail("generic", "a real source")?;
    let parent = ses("ses_mail_parent");
    let source: i64 = store.connection().query_row(
        "SELECT admitted_seq FROM session_operation_delivery_pending",
        [],
        |row| row.get(0),
    )?;
    let data = grapt_store::operation_mail::OperationMailPresented {
        session: parent.clone(),
        input: msg("msg_delivery_generic"),
        excerpt: None,
        source_seq: grapt_types::EventSeq::new(u64::try_from(source)?),
        attempt: PhysicalAttemptId::new("unreserved_attempt").ok_or("attempt")?,
        step: StepNumber::new(1).ok_or("step")?,
    }
    .encode();
    let writer = store.fencing_token(&AggregateId::Session(parent.clone()))?;
    let tx = store.governed_transaction()?;
    let result = EventStore::append_within(
        &tx,
        grapt_store::AppendInput {
            id: &ev("evt_agent_mail_msg_delivery_generic"),
            aggregate: AggregateId::Session(parent),
            writer,
            kind_name: "session.subagent-mail.presented",
            version: grapt_types::EventVersion::new(1).ok_or("version")?,
            created_ms: 22,
            data: &data,
        },
        &mut [],
    );
    let error = result
        .err()
        .ok_or("generic append fabricated a presentation without a permit")?;
    assert!(
        error.to_string().contains("atomic capture owner"),
        "{error}"
    );
    Ok(())
}

/// SC-REL-07a: a presented-mail capacity refusal is typed, so the request
/// assembly asks for compaction by kind, while the String projection keeps
/// its exact text for every existing caller.
#[test]
fn a_presented_mail_capacity_refusal_is_classified_and_keeps_its_text() -> TestResult {
    let mut store = published_mail("bounded", "child output")?;
    let batch = mail_batch(&store, "ses_mail_parent", 1)?.ok_or("missing batch")?;
    capture_mail(&mut store, &batch, "ses_mail_parent", 1, true, true)?;
    let session = ses("ses_mail_parent");
    let mut budget = 0usize;
    let refused =
        presented_rows_classified(&store, &session, None, None, u64::MAX, Some(&mut budget))
            .err()
            .ok_or("a capture past its source budget was presented")?;
    let PresentedRowsError::SourceBytes { charge, remaining } = refused else {
        panic!("a source-budget overflow was not a capacity: {refused:?}")
    };
    assert_eq!(remaining, 0);
    assert!(charge > 0);
    assert_eq!(
        refused.to_string(),
        "conversation exceeds bounded request context; compaction required"
    );
    assert_eq!(
        presented_rows_classified(&store, &session, None, None, u64::MAX, None)?.len(),
        1
    );
    Ok(())
}

#[test]
fn a_result_wakes_its_parent_once_and_never_through_a_stop() -> TestResult {
    use crate::inbox::{Inbox, InboxError, SyntheticAdmitRequest};
    let parent = ses("ses_mail_parent");
    let (clock, ids) = (grapt_store::SystemClock, grapt_store::OsRandomIds::seed()?);
    let authorities = grapt_types::DeterministicAuthorities::new(&clock, &ids);
    let project = grapt_types::ProjectId::new("prj_mail").ok_or("project")?;
    let seed =
        crate::SessionSeed::new(project, "/", "parent")?.with_requested_id(parent.clone())?;
    let mut store = EventStore::open_in_memory()?;
    crate::create_session(&mut store, &authorities, &seed, &mut [])?;
    let mut store = mail_store_on(store)?;
    let stopped = SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted);
    finished_mail(&mut store, "stopped", stopped)?;
    let mut inbox = Inbox::new(store)?;
    assert_eq!(inbox.unwoken_agent_result(&parent)?, None);
    finished_mail(inbox.store_mut(), "answered", completed("done")?)?;
    assert_eq!(inbox.unwoken_agent_result(&parent)?, Some(op("answered")));
    let (event, input) = (ev("evt_unused"), msg("msg_wake"));
    let wake = || SyntheticAdmitRequest {
        event_id: &event,
        session: &parent,
        input: &input,
        text: "read the result",
        description: None,
        metadata: None,
        delivery: grapt_types::DeliveryMode::Steer,
        resume: true,
        created_ms: 20,
    };
    let woken = |inbox: &mut Inbox| {
        let admitted = inbox.admit_agent_result_wake(wake(), &op("answered"));
        admitted.map(|admitted| admitted.is_some())
    };
    // A run that failed or was interrupted is not gone on with until a later
    // one succeeds.
    use crate::execution::{begin, settle, Outcome};
    let run = |name: &str| grapt_types::ExecutionId::new(format!("exe_{name}")).ok_or("execution");
    for (name, outcome) in [
        ("failed", Outcome::Failed),
        ("interrupted", Outcome::Interrupted),
        ("succeeded", Outcome::Succeeded),
    ] {
        begin(inbox.store_mut(), &authorities, &parent, &run(name)?)?;
        settle(
            inbox.store_mut(),
            &authorities,
            &parent,
            &run(name)?,
            outcome,
        )?;
        let owed = inbox.unwoken_agent_result(&parent)?.is_some();
        assert_eq!(owed, outcome == Outcome::Succeeded);
        assert!(owed || !woken(&mut inbox)?);
    }
    // The wake was decided on, and a prompt came before its admission: queued,
    // then taken, then running, it keeps the Session.
    inbox.admit(crate::inbox::AdmitRequest {
        event_id: &ev("evt_prompt"),
        session: &parent,
        input: &msg("msg_prompt"),
        text: "something new",
        delivery: grapt_types::DeliveryMode::Steer,
        resume: true,
        created_ms: 19,
    })?;
    assert!(!woken(&mut inbox)?);
    let scope = crate::inbox::PromoteScope::Steer;
    inbox.promote_next(&parent, scope, &mut || ev("evt_taken"), 19)?;
    assert!(!woken(&mut inbox)?);
    begin(inbox.store_mut(), &authorities, &parent, &run("prompt")?)?;
    assert!(!woken(&mut inbox)?);
    let ended = (run("prompt")?, Outcome::Succeeded);
    settle(inbox.store_mut(), &authorities, &parent, &ended.0, ended.1)?;
    assert!(woken(&mut inbox)?);
    assert_eq!(inbox.unwoken_agent_result(&parent)?, None);
    assert_eq!(
        inbox.admit_agent_result_wake(wake(), &op("answered"))?,
        None
    );
    finished_mail(inbox.store_mut(), "late", completed("too late")?)?;
    inbox.hold_native_mail_wakes(&parent, 21)?;
    assert!(matches!(
        inbox.admit_agent_result_wake(wake(), &op("late")),
        Err(InboxError::NativeWakeHeld)
    ));
    Ok(())
}
