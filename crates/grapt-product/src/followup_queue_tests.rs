//! A followup whose queue commit answer is lost is read back and never
//! reported as refused, and one durable followup only ever gets one wake.
use super::*;
use crate::followup::{queue, take_wake, OwnedMessage};
use std::sync::atomic::{AtomicBool, Ordering};

/// Runs a commit, then panics once: the commit is durable and its answer lost.
#[derive(Debug)]
struct PanicAfterCommit(AtomicBool);

impl grapt_store::commit_executor::CommitExecutor for PanicAfterCommit {
    fn execute(&self, work: &mut dyn FnMut()) {
        work();
        if self.0.swap(false, Ordering::SeqCst) {
            panic!("injected panic after COMMIT");
        }
    }
}

/// Panics once in place of a commit: the transaction rolls back and the
/// answer is as uncertain as a lost one.
#[derive(Debug)]
struct PanicBeforeCommit(AtomicBool);

impl grapt_store::commit_executor::CommitExecutor for PanicBeforeCommit {
    fn execute(&self, work: &mut dyn FnMut()) {
        if self.0.swap(false, Ordering::SeqCst) {
            panic!("injected panic before COMMIT");
        }
        work();
    }
}

/// The sender's `followup_task` call, which a queued followup must cite.
fn manifest(fixture: &Fixture, call: &ToolCallId) -> TestResult {
    let (parent, call) = (fixture.parent.clone(), call.clone());
    on_writer(&fixture.app, move |held| {
        let aggregate = grapt_store::event::AggregateId::Session(parent.clone());
        let writer = held.store().fencing_token(&aggregate)?;
        let data = serde_json::json!({"sessionID": parent.as_str(),
        "assistantMessageID": "msg_sender", "callID": call.as_str(), "name": "followup_task"});
        held.store_mut()
            .append(
                grapt_store::AppendInput {
                    id: &format!("evt_source_{}", call.as_str()).parse()?,
                    aggregate,
                    writer,
                    kind_name: "session.tool.input.started",
                    version: grapt_types::EventVersion::new(1).ok_or("version")?,
                    created_ms: 2,
                    data: &data,
                },
                &mut [],
            )?
            .1
            .discard();
        Ok(())
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_queue_answer_reads_the_followup_back_and_keeps_its_wake() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let call = ToolCallId::new("call_lost_queue").ok_or("call")?;
    manifest(&fixture, &call)?;
    fixture.app.on_writer(|held| {
        held.store_mut()
            .install_commit_executor(Arc::new(PanicAfterCommit(AtomicBool::new(true))))
    })?;
    let message = Arc::new(OwnedMessage {
        sender: fixture.parent.clone(),
        target: fixture.child.clone(),
        call,
        text: "more work".to_owned(),
        created_ms: 3,
    });
    let receipt = match queue(&fixture.app, &message) {
        Ok(receipt) => receipt,
        Err(crate::followup::SubmissionError::Refused(detail)) => {
            return Err(format!("a committed followup was reported refused: {detail}").into())
        }
        Err(crate::followup::SubmissionError::Unconfirmed(detail)) => {
            return Err(format!("the read-back did not confirm the followup: {detail}").into())
        }
    };
    let wake =
        take_wake(&fixture.app, &receipt).map_err(|_| "the read-back wake was unconfirmed")?;
    assert!(wake.is_some(), "the committed followup lost its wake");
    let message = receipt.message.clone();
    let durable = on_writer(&fixture.app, move |held| {
        Ok(subagent_service::followup_on(held.store(), &message)?)
    })?;
    assert_eq!(
        durable.map(|followup| followup.state),
        Some(grapt_session::subagent::FollowupState::Queued)
    );
    Ok(())
}

/// Queues once and takes that followup's wake, then queues an exact retry
/// whose writer turn `fault` makes uncertain. The retry must not wake it too.
fn retry_after(
    tag: &str,
    fault: Arc<dyn grapt_store::commit_executor::CommitExecutor>,
) -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let call = ToolCallId::new(format!("call_{tag}")).ok_or("call")?;
    manifest(&fixture, &call)?;
    let message = Arc::new(OwnedMessage {
        sender: fixture.parent.clone(),
        target: fixture.child.clone(),
        call,
        text: "more work".to_owned(),
        created_ms: 3,
    });
    let first = queue(&fixture.app, &message).map_err(|_| "the first queue was refused")?;
    let woken = take_wake(&fixture.app, &first)
        .map_err(|_| "the first wake was unconfirmed")?
        .ok_or("the first queue took no wake")?;
    fixture
        .app
        .on_writer(move |held| held.store_mut().install_commit_executor(fault))?;
    let retry = queue(&fixture.app, &message).map_err(|_| "the retry was refused")?;
    assert_eq!(
        retry.message, first.message,
        "the retry queued a second row"
    );
    assert!(
        take_wake(&fixture.app, &retry)
            .map_err(|_| "the retry's wake was unconfirmed")?
            .is_none(),
        "one durable followup took a second wake"
    );
    drop(woken);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exact_retry_whose_answer_is_lost_never_takes_a_second_wake() -> TestResult {
    retry_after(
        "lost_retry",
        Arc::new(PanicAfterCommit(AtomicBool::new(true))),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rolled_back_retry_reading_another_callers_followup_never_takes_its_wake() -> TestResult {
    retry_after(
        "rolled_back_retry",
        Arc::new(PanicBeforeCommit(AtomicBool::new(true))),
    )
}

/// Queues a followup and takes its wake, cancels it durably if `settled`,
/// then drops the wake and offers the receipt read while it was queued.
fn stale_receipt_wakes(tag: &str, settled: bool) -> Result<bool, Box<dyn std::error::Error>> {
    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let call = ToolCallId::new(format!("call_{tag}")).ok_or("call")?;
    manifest(&fixture, &call)?;
    let message = Arc::new(OwnedMessage {
        sender: fixture.parent.clone(),
        target: fixture.child.clone(),
        call,
        text: "more work".to_owned(),
        created_ms: 3,
    });
    let receipt = queue(&fixture.app, &message).map_err(|_| "the queue was refused")?;
    let winner = take_wake(&fixture.app, &receipt)
        .map_err(|_| "the first wake was unconfirmed")?
        .ok_or("the first queue took no wake")?;
    if settled {
        let (message, generation) = (
            receipt.message.clone(),
            fixture.app.coordination.runtime_generation,
        );
        let cancelled = on_writer(&fixture.app, move |held| {
            Ok(subagent_service::cancel_followup_on(
                held.store_mut(),
                &message,
                generation,
                grapt_session::subagent::FollowupCancelReason::Interrupted,
                4,
            )?)
        })?;
        assert_eq!(cancelled, 1, "the followup was not settled");
    }
    drop(winner);
    Ok(take_wake(&fixture.app, &receipt)
        .map_err(|_| "the stale wake was unconfirmed")?
        .is_some())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_receipt_never_wakes_a_followup_already_settled() -> TestResult {
    assert!(
        !stale_receipt_wakes("settled_wake", true)?,
        "a stale queued receipt took a second wake after the winner settled"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wake_released_before_settling_leaves_the_followup_wakeable() -> TestResult {
    assert!(
        stale_receipt_wakes("released_wake", false)?,
        "a followup still queued after its wake ended could not be woken"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_did_not_admit_a_stranded_followup_still_wakes_it() -> TestResult {
    let fixture = Fixture::new(SubagentMode::Background)?;
    claim_single_prompt(&fixture.app, &fixture.child)?;
    let call = ToolCallId::new("call_stranded_wake").ok_or("call")?;
    manifest(&fixture, &call)?;
    let message = Arc::new(OwnedMessage {
        sender: fixture.parent.clone(),
        target: fixture.child.clone(),
        call,
        text: "more work".to_owned(),
        created_ms: 3,
    });
    // A concurrent queue or an exact retry finds the row it did not admit.
    let stranded = grapt_session::subagent::FollowupReceipt {
        admitted: false,
        ..queue(&fixture.app, &message).map_err(|_| "the queue was refused")?
    };
    let retry =
        |receipt| take_wake(&fixture.app, receipt).map_err(|_| "the retry's wake was unconfirmed");
    let woken = retry(&stranded)?.ok_or("the retry left a queued followup asleep")?;
    assert!(retry(&stranded)?.is_none(), "a second retry woke it too");
    drop(woken);
    let (message, generation) = (
        stranded.message.clone(),
        fixture.app.coordination.runtime_generation,
    );
    let settled = on_writer(&fixture.app, move |held| {
        subagent_service::cancel_followup_on(
            held.store_mut(),
            &message,
            generation,
            grapt_session::subagent::FollowupCancelReason::Interrupted,
            4,
        )?;
        Ok(subagent_service::followup_on(held.store(), &message)?)
    })?
    .ok_or("the followup vanished")?;
    assert!(
        retry(&settled)?.is_none(),
        "a retry woke a settled followup"
    );
    Ok(())
}

#[test]
fn followup_submission_keeps_the_store_authorization_cause() -> TestResult {
    use std::error::Error;

    let fixture = Fixture::new(SubagentMode::Background)?;
    let principal =
        crate::undo_route::route_capacity_tests::host_principal(&fixture._root.0, &fixture.app)?;
    let foreign = "ses_foreign".parse()?;
    let call = ToolCallId::new("call_foreign_followup").ok_or("call")?;
    let error = crate::followup::submit(
        &fixture.app,
        &fixture.parent,
        &foreign,
        &principal,
        &call,
        "work",
    )
    .err()
    .ok_or("the other family accepted the followup")?;
    assert_eq!(
        error.to_string(),
        "agent message: the target is outside this agent family"
    );
    assert!(matches!(
        error
            .source()
            .and_then(Error::source)
            .and_then(|cause| cause.downcast_ref::<subagent_service::SubagentError>()),
        Some(subagent_service::SubagentError::AgentMessage { .. })
    ));
    Ok(())
}
