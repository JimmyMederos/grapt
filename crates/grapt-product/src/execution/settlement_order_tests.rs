//! Direct regression witnesses for wake/active settlement lock ordering,
//! immediate idle availability after settlement, and terminal-before-busy SSE
//! serialization under `CustodyHold`.

use std::sync::{Arc, Barrier};
use std::time::Duration;

use super::{OsRandomIds, SystemClock};
use crate::execution::observations;
use crate::execution_started::Started;
use crate::session_status::{LiveActiveExecutions, SessionStatusEmitter};
use grapt_engine::wake_custody::{StopAdmission, WakeSlots};
use grapt_types::{DeterministicAuthorities, ExecutionId, SessionId};
use tokio::sync::watch;

fn test_hub_and_active() -> Result<
    (
        Arc<crate::application::DogfoodEventHub>,
        Arc<LiveActiveExecutions>,
    ),
    String,
> {
    let hub = crate::application::event_hub()?;
    let ids = Arc::new(OsRandomIds::seed().map_err(|error| error.to_string())?);
    let clock = Arc::new(SystemClock);
    let emitter = Arc::new(SessionStatusEmitter::new(ids, clock, Arc::clone(&hub)));
    let active = Arc::new(LiveActiveExecutions::with_status(emitter));
    Ok((hub, active))
}

fn next_frame_text(
    subscriber: &grapt_api::wire::DogfoodEventSubscription,
    label: &str,
) -> Result<String, String> {
    let frame = subscriber
        .next_frame()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("missing {label}"))?;
    Ok(String::from_utf8_lossy(&frame).into_owned())
}

fn begun_terminal() -> Result<
    (
        SessionId,
        ExecutionId,
        grapt_session::execution::Observation,
    ),
    String,
> {
    let mut store = grapt_store::EventStore::open_in_memory().map_err(|error| error.to_string())?;
    let ids = OsRandomIds::seed().map_err(|error| error.to_string())?;
    let clock = SystemClock;
    let authorities = DeterministicAuthorities::new(&clock, &ids);
    let seed = grapt_session::SessionSeed::new(
        grapt_types::ProjectId::new("prj_settle_order").ok_or("project id")?,
        "/work/settle-order",
        "settle-order",
    )
    .map_err(|error| error.to_string())?;
    let session = grapt_session::create_session(&mut store, &authorities, &seed, &mut [])
        .map_err(|error| error.to_string())?
        .session;
    let execution = ExecutionId::new("exe_settle_one").ok_or("execution id")?;
    grapt_session::execution::begin(&mut store, &authorities, &session, &execution)
        .map_err(|error| error.to_string())?;
    let observation = grapt_session::execution::settle(
        &mut store,
        &authorities,
        &session,
        &execution,
        grapt_session::execution::Outcome::Succeeded,
    )
    .map_err(|error| error.to_string())?;
    Ok((session, execution, observation))
}

#[tokio::test]
async fn reserve_idle_succeeds_immediately_when_turn_leaves_active_and_emits_idle(
) -> Result<(), String> {
    let (hub, active) = test_hub_and_active()?;
    let subscriber = hub.subscribe_host().map_err(|error| error.to_string())?;
    let _connected = subscriber.next_frame().map_err(|error| error.to_string())?;

    let slots = WakeSlots::default();
    let session = "ses_settle_idle"
        .parse::<SessionId>()
        .map_err(|error| error.to_string())?;
    let execution = ExecutionId::new("exe_settle_idle").ok_or("execution id")?;
    let (_shutdown_tx, shutdown) = watch::channel(false);
    let (started, _accepted) = Started::channel();

    let reservation = slots.reserve(&session).map_err(|error| error.to_string())?;
    let completion = reservation.completion();
    let wake = reservation
        .enter(|| started.settle(Ok(())), shutdown.clone())
        .await
        .map_err(|error| error.to_string())?
        .ok_or("wake cancelled unexpectedly")?;
    let guard = active
        .register(session.clone(), execution.clone(), 4)
        .map_err(|error| error.to_string())?;
    let (_preparing, _cancelled) = active.prepare(session.clone());
    let busy_frame = subscriber
        .next_frame()
        .map_err(|error| error.to_string())?
        .ok_or("missing busy frame")?;
    assert!(String::from_utf8_lossy(&busy_frame).contains("\"type\":\"busy\""));
    assert!(
        slots.reserve_idle(&session).is_err(),
        "reserve_idle must fail while execution holds wake admission"
    );

    // Atomic settlement releases Slot::state (outer) -> active.sessions (inner)
    // while keeping CustodyHold alive across SSE publication.
    let (custody_hold, owe_idle) =
        wake.release_admission_with(Some(completion), || guard.settle_under_lock());
    assert!(owe_idle, "busy execution must owe an idle edge");
    assert!(
        active.projected(vec![session.clone()]).is_empty(),
        "settled execution must have left the active registry"
    );
    // Even before CustodyHold drops, reserve_idle succeeds on the first try.
    let idle = slots
        .reserve_idle(&session)
        .map_err(|error| format!("reserve_idle failed immediately after settlement: {error}"))?;
    drop(idle);

    // StopReservation::drained also sees zero owners and full permits immediately.
    let StopAdmission::Owner(mut stop, ()) = slots
        .reserve_stop(&session, false, false, None, || Ok::<_, String>((None, ())))
        .map_err(|error| error.to_string())?
    else {
        return Err("expected stop owner".into());
    };
    let permit = stop.drained().await.map_err(|error| error.to_string())?;
    drop(permit);
    stop.release_admission(true, None)
        .map_err(|error| error.to_string())?;
    stop.finish(Ok(()));

    active.publish_idle_if_owed(&session, owe_idle);
    let idle_frame = subscriber
        .next_frame()
        .map_err(|error| error.to_string())?
        .ok_or("missing idle frame")?;
    assert!(String::from_utf8_lossy(&idle_frame).contains("\"type\":\"idle\""));
    drop(custody_hold);

    // Abnormal/drop-style release via `release_under_lock` also frees `reserve_idle`
    // atomically without an "idle while wake held" window.
    let execution2 = ExecutionId::new("exe_settle_abort").ok_or("execution id")?;
    let reservation2 = slots.reserve(&session).map_err(|error| error.to_string())?;
    let completion2 = reservation2.completion();
    let wake2 = reservation2
        .enter(|| started.settle(Ok(())), shutdown)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("wake2 cancelled unexpectedly")?;
    let guard2 = active
        .register(session.clone(), execution2, 4)
        .map_err(|error| error.to_string())?;
    let (custody_hold2, pending_release) =
        wake2.release_admission_with(Some(completion2), || guard2.release_under_lock());
    assert!(active.projected(vec![session.clone()]).is_empty());
    let idle2 = slots
        .reserve_idle(&session)
        .map_err(|error| format!("reserve_idle failed after release_under_lock: {error}"))?;
    drop(idle2);
    pending_release.finish();
    drop(custody_hold2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_reserve_stop_and_settlement_never_deadlocks() -> Result<(), String> {
    let (_, active) = test_hub_and_active()?;
    let slots = Arc::new(WakeSlots::default());
    let session = "ses_deadlock_probe"
        .parse::<SessionId>()
        .map_err(|error| error.to_string())?;
    let (_shutdown_tx, shutdown) = watch::channel(false);

    for round in 0..100u32 {
        let execution = ExecutionId::new(format!("exe_round_{round}")).ok_or("execution id")?;
        let (started, _accepted) = Started::channel();
        let reservation = slots.reserve(&session).map_err(|error| error.to_string())?;
        let completion = reservation.completion();
        let wake = reservation
            .enter(|| started.settle(Ok(())), shutdown.clone())
            .await
            .map_err(|error| error.to_string())?
            .ok_or("wake cancelled unexpectedly")?;
        let guard = active
            .register(session.clone(), execution, 4)
            .map_err(|error| error.to_string())?;

        let use_release_path = round % 2 == 1;
        let barrier = Barrier::new(2);
        let stop_result = std::thread::scope(|scope| {
            let barrier_ref = &barrier;
            let slots_ref = &slots;
            let active_ref = &active;
            let session_ref = &session;

            let stopper = scope.spawn(move || {
                barrier_ref.wait();
                slots_ref.reserve_stop(session_ref, false, false, None, || {
                    let target = active_ref
                        .cancel_target(session_ref, None)
                        .map_err(|error| error.to_string())?;
                    Ok::<_, String>((target, ()))
                })
            });

            let settler = scope.spawn(move || {
                barrier_ref.wait();
                if use_release_path {
                    let (hold, pending) = wake
                        .release_admission_with(Some(completion), || guard.release_under_lock());
                    pending.finish();
                    drop(hold);
                } else {
                    let (hold, owe_idle) =
                        wake.release_admission_with(Some(completion), || guard.settle_under_lock());
                    active_ref.publish_idle_if_owed(session_ref, owe_idle);
                    drop(hold);
                }
            });

            settler
                .join()
                .map_err(|_| format!("settler panicked on round {round}"))?;
            stopper
                .join()
                .map_err(|_| format!("stopper panicked on round {round}"))
        })?;

        let StopAdmission::Owner(mut stop, ()) = stop_result.map_err(|error| error.to_string())?
        else {
            return Err("expected stop owner".into());
        };
        let permit = stop.drained().await.map_err(|error| error.to_string())?;
        drop(permit);
        stop.release_admission(true, None)
            .map_err(|error| error.to_string())?;
        stop.finish(Ok(()));
        assert!(
            slots.reserve_idle(&session).is_ok(),
            "round {round} left wake slot busy after stop + settlement"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custody_hold_orders_terminal_sse_before_successor_busy() -> Result<(), String> {
    let (hub, active) = test_hub_and_active()?;
    let subscriber = hub.subscribe_host().map_err(|error| error.to_string())?;
    let _connected = subscriber.next_frame().map_err(|error| error.to_string())?;

    let (session, execution1, observation1) = begun_terminal()?;
    let slots = Arc::new(WakeSlots::default());
    let (_shutdown_tx, shutdown) = watch::channel(false);
    let (started1, _accepted1) = Started::channel();

    let reservation1 = slots.reserve(&session).map_err(|error| error.to_string())?;
    let completion1 = reservation1.completion();
    let wake1 = reservation1
        .enter(|| started1.settle(Ok(())), shutdown.clone())
        .await
        .map_err(|error| error.to_string())?
        .ok_or("wake1 cancelled unexpectedly")?;
    let guard1 = active
        .register(session.clone(), execution1, 4)
        .map_err(|error| error.to_string())?;
    let (preparing1, _cancelled1) = active.prepare(session.clone());
    let first_busy = subscriber
        .next_frame()
        .map_err(|error| error.to_string())?
        .ok_or("missing first busy frame")?;
    assert!(String::from_utf8_lossy(&first_busy).contains("\"type\":\"busy\""));
    drop(preparing1);

    // Settle E1's admission and active entry while holding CustodyHold.
    let (custody_hold, owe_idle) =
        wake1.release_admission_with(Some(completion1), || guard1.settle_under_lock());

    // Admit successor E2 while E1 still holds CustodyHold across SSE publication.
    let reservation2 = slots.reserve(&session).map_err(|error| error.to_string())?;
    let (started2, mut accepted2) = Started::channel();
    let (release_e2_tx, release_e2_rx) = tokio::sync::oneshot::channel::<()>();
    let successor_active = Arc::clone(&active);
    let successor_session = session.clone();
    let successor_shutdown = shutdown.clone();
    let successor_started = started2.clone();
    let successor = tokio::spawn(async move {
        let wake2 = reservation2
            .enter(|| successor_started.settle(Ok(())), successor_shutdown)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "wake2 cancelled".to_owned())?;
        let execution2 = ExecutionId::new("exe_settle_two").ok_or("execution2 id")?;
        let guard2 = successor_active
            .register(successor_session.clone(), execution2, 4)
            .map_err(|error| error.to_string())?;
        let (_preparing2, _cancelled2) = successor_active.prepare(successor_session.clone());
        successor_started.settle(Ok(()));
        let _ = release_e2_rx.await;
        let (hold2, owe_idle2) = wake2.release_admission_with(None, || guard2.settle_under_lock());
        successor_active.publish_idle_if_owed(&successor_session, owe_idle2);
        drop(hold2);
        Ok::<_, String>(())
    });

    // While E1 holds CustodyHold, E2 must neither prematurely settle `started2`
    // nor register in `active` or emit `busy`.
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        matches!(
            accepted2.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "sole successor must wait for CustodyHold instead of settling HTTP 200 before registering"
    );
    assert!(
        active.projected(vec![session.clone()]).is_empty(),
        "successor must not register in active while predecessor holds CustodyHold"
    );

    // Publish E1's terminal SSE frames under CustodyHold, then release CustodyHold.
    active.publish_idle_if_owed(&session, owe_idle);
    let _ = observations::publish_observation(&active, &hub, &session, observation1);
    drop(custody_hold);

    // Now E2 acquires custody, registers in active, emits busy, and settles started2.
    tokio::time::timeout(Duration::from_secs(5), &mut accepted2)
        .await
        .map_err(|_| "successor did not acknowledge after CustodyHold dropped")?
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    assert!(
        !active.projected(vec![session.clone()]).is_empty(),
        "successor must be registered in active by the time started2 settles"
    );

    // Verify exact SSE frame order: E1 idle -> E1 execution.succeeded -> E2 busy.
    let frame1 = next_frame_text(&subscriber, "frame1")?;
    let frame2 = next_frame_text(&subscriber, "frame2")?;
    let frame3 = next_frame_text(&subscriber, "frame3")?;
    assert!(
        frame1.contains("\"type\":\"idle\""),
        "expected E1 idle first, got: {frame1}"
    );
    assert!(
        frame2.contains("session.execution.succeeded"),
        "expected E1 terminal second, got: {frame2}"
    );
    assert!(
        frame3.contains("\"type\":\"busy\""),
        "expected E2 busy third, got: {frame3}"
    );

    let _ = release_e2_tx.send(());
    successor.await.map_err(|error| error.to_string())??;
    Ok(())
}
