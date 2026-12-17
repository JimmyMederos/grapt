//! A background child admitted but never started must not strand its parent.
//!
//! Each "turn" runs what the parent does before every coding request:
//! reconcile its mailbox, then prepare the mail batch for that step. A
//! restart is a fresh runtime generation followed by dead-generation recovery.

use super::*;

const PARENT: &str = "ses_mail_parent";

fn limits() -> Result<DeliveryLimits, Box<dyn std::error::Error>> {
    Ok(DeliveryLimits::new(64, 1024 * 1024).ok_or("limits")?)
}

fn restart(store: &mut EventStore, now: i64) -> Result<Vec<SubagentOperationId>, SubagentError> {
    let generation = service::next_generation_on(store)?;
    service::settle_dead_generation_on(store, generation, now)
}

/// One parent turn: returns how many results the request would carry.
fn parent_turn(store: &mut EventStore, step: u32) -> Result<usize, Box<dyn std::error::Error>> {
    service::reconcile_mail_on(store, &ses(PARENT), limits()?, &|| false)?
        .ok_or("reconciliation was cancelled")?;
    let Some(batch) = mail_batch(store, PARENT, step)? else {
        return Ok(0);
    };
    capture_mail(store, &batch, PARENT, step, true, true)?;
    Ok(batch.contents().len())
}

/// The run generation, claim generation and delivery state of one row.
type Generations = (Option<i64>, Option<i64>, String);

fn generations(store: &EventStore, name: &str) -> Result<Generations, Box<dyn std::error::Error>> {
    Ok(store.connection().query_row(
        "SELECT run_generation, claim_generation, delivery FROM subagent_operation
             WHERE operation_id = ?1",
        [name],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?)
}

fn admit(store: &mut EventStore, name: &str) -> TestResult {
    let admission = admission(
        name,
        &format!("ses_{name}"),
        PARENT,
        SubagentMode::Background,
    );
    service::open_on(store, &admission, 10)?;
    Ok(())
}

/// Two parent turns after a restart, then two more after a second restart:
/// the notice is carried exactly once and every later turn is clean.
fn four_turns_across_two_restarts(store: &mut EventStore) -> TestResult {
    assert_eq!(
        parent_turn(store, 1)?,
        1,
        "the cancellation notice was not presented"
    );
    assert_eq!(parent_turn(store, 2)?, 0, "the notice was presented twice");
    assert_eq!(
        pending_mail(store)?,
        0,
        "the presented notice kept its capacity"
    );
    assert!(
        restart(store, 40)?.is_empty(),
        "restart settled a delivered child"
    );
    assert_eq!(parent_turn(store, 3)?, 0);
    assert_eq!(parent_turn(store, 4)?, 0);
    assert_eq!(
        captured_mail(store)?,
        1,
        "the notice was captured more than once"
    );
    Ok(())
}

fn assert_never_started_notice(store: &EventStore, name: &str) -> TestResult {
    assert_eq!(
        generations(store, name)?,
        (Some(0), Some(0), "delivered".to_owned()),
        "the never-started terminal was not claimed under its explicit generation"
    );
    let replay = replay_mail(store, PARENT)?;
    assert_eq!(replay.len(), 1, "the parent saw {} notices", replay.len());
    assert!(
        replay[0].1.contains("process-loss"),
        "the notice does not say the child was lost: {}",
        replay[0].1
    );
    Ok(())
}

#[test]
fn an_unstarted_background_child_reaches_its_parent_once_across_restarts() -> TestResult {
    let mut store = mail_store()?;
    admit(&mut store, "pending")?;

    assert_eq!(restart(&mut store, 20)?, vec![op("pending")]);
    assert_eq!(
        generations(&store, "pending")?,
        (Some(0), None, "unclaimed".to_owned()),
        "recovery did not record that the child never started"
    );
    four_turns_across_two_restarts(&mut store)?;
    assert_never_started_notice(&store, "pending")
}

#[test]
fn a_stranded_never_started_terminal_is_repaired_on_restart_and_delivered_once() -> TestResult {
    let mut store = mail_store()?;
    admit(&mut store, "stranded")?;
    restart(&mut store, 20)?;
    // An earlier build settled the admission without any run generation.
    let tx = store.governed_transaction()?;
    tx.execute(
        "UPDATE subagent_operation SET run_generation = NULL WHERE operation_id = 'stranded'",
        [],
    )?;
    tx.commit()?.discard();
    assert!(
        matches!(
            service::reconcile_mail_on(&mut store, &ses(PARENT), limits()?, &|| false),
            Err(SubagentError::Corruption { .. })
        ),
        "the fixture does not reproduce the stranded parent"
    );

    assert!(
        restart(&mut store, 30)?.is_empty(),
        "repair re-settled a terminal"
    );
    assert_eq!(
        generations(&store, "stranded")?,
        (Some(0), None, "unclaimed".to_owned())
    );
    four_turns_across_two_restarts(&mut store)?;
    assert_never_started_notice(&store, "stranded")
}

#[test]
fn a_started_child_lost_with_its_runtime_keeps_its_own_generation() -> TestResult {
    let mut store = mail_store()?;
    admit(&mut store, "started")?;
    assert_eq!(
        service::start_on(&mut store, &op("started"), RuntimeGeneration::new(1), 11)?,
        CasOutcome::Applied
    );

    assert_eq!(restart(&mut store, 20)?, vec![op("started")]);
    assert_eq!(
        generations(&store, "started")?,
        (Some(1), None, "unclaimed".to_owned()),
        "a started child lost the generation it ran under"
    );
    four_turns_across_two_restarts(&mut store)?;
    assert_eq!(
        generations(&store, "started")?,
        (Some(1), Some(1), "delivered".to_owned())
    );
    Ok(())
}

#[test]
fn an_admission_settled_before_start_is_deliverable() -> TestResult {
    let mut store = mail_store()?;
    for (name, terminal) in [
        (
            "refused",
            SubagentTerminal::Failed {
                error: "submission refused".into(),
            },
        ),
        (
            "stopped",
            SubagentTerminal::Cancelled(SubagentCancelReason::Interrupted),
        ),
    ] {
        admit(&mut store, name)?;
        assert_eq!(
            service::settle_admitted_on(&mut store, &op(name), &terminal, 12)?,
            CasOutcome::Applied
        );
        assert_eq!(
            generations(&store, name)?,
            (Some(0), None, "unclaimed".to_owned())
        );
    }
    assert_eq!(parent_turn(&mut store, 1)?, 2);
    assert_eq!(parent_turn(&mut store, 2)?, 0);
    for name in ["refused", "stopped"] {
        assert_eq!(
            generations(&store, name)?,
            (Some(0), Some(0), "delivered".to_owned())
        );
    }
    Ok(())
}
