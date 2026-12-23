use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use grapt_types::SessionId;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use super::{workspace_key, WakeCustody, WakeError, WakeSlots, PER_SESSION};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

#[test]
fn workspace_key_preserves_the_canonicalization_error() -> std::io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path().join("missing");
    let legacy = std::fs::canonicalize(&root)
        .err()
        .ok_or_else(|| std::io::Error::other("fixture unexpectedly exists"))?;
    let Err(error) = workspace_key(&root) else {
        panic!("wake custody accepted an absent workspace");
    };
    assert!(matches!(error, WakeError::WorkspaceRoot(_)));
    let source = error
        .source()
        .and_then(|cause| cause.downcast_ref::<std::io::Error>());
    assert_eq!(
        source.map(std::io::Error::kind),
        Some(std::io::ErrorKind::NotFound)
    );
    assert_eq!(error.to_string(), legacy.to_string());
    Ok(())
}

#[tokio::test]
async fn acquired_followup_custody_cannot_run_another_session() -> TestResult {
    let slots = WakeSlots::default();
    let session: SessionId = "ses_followup_owner".parse()?;
    let other: SessionId = "ses_followup_foreign".parse()?;
    let (_shutdown, stopped) = watch::channel(false);
    let guard = slots
        .reserve(&session)?
        .enter(|| {}, stopped.clone())
        .await?
        .ok_or("fixture wake was cancelled")?;
    assert!(guard.require_session(&other).is_err());
    assert!(WakeCustody::Acquired(guard)
        .enter(&other, || {}, stopped)
        .await
        .is_err());
    assert!(
        slots.reserve_idle(&session).is_ok(),
        "refused custody retained its permit"
    );
    Ok(())
}

#[tokio::test]
async fn rewind_reservation_excludes_active_and_admitted_wakes() -> TestResult {
    let slots = WakeSlots::default();
    let session: SessionId = "ses_rewind_idle".parse()?;
    let other: SessionId = "ses_rewind_other".parse()?;
    let idle = slots.reserve_idle(&session)?;
    assert!(slots.reserve(&session).is_err());
    assert!(slots.reserve_idle(&session).is_err());
    drop(idle);
    let owner = slots.reserve(&session)?;
    assert!(slots.reserve_idle(&session).is_err());
    let waiter = slots.reserve(&session)?;
    let (_shutdown, stopped) = watch::channel(false);
    let owner = owner
        .enter(|| {}, stopped.clone())
        .await?
        .ok_or("owner was cancelled")?;
    assert!(slots.reserve_idle(&session).is_err());
    slots.cancel_waiters(&session);
    assert!(waiter.enter(|| {}, stopped).await?.is_none());
    drop(owner);
    let _idle = slots.reserve_idle(&session)?;
    let _other = slots.reserve(&other)?;
    Ok(())
}

/// Helpers that end together ask at once: one is given the parent, and a prompt
/// that came first leaves it to none of them.
#[test]
fn an_idle_only_wake_is_given_to_one_caller_and_never_beside_a_prompt() -> TestResult {
    let slots = WakeSlots::default();
    let session: SessionId = "ses_idle_only".parse()?;
    let start = std::sync::Barrier::new(8);
    let ask = || {
        start.wait();
        slots.reserve_if_idle(&session)
    };
    let given = std::thread::scope(|scope| {
        let asked = [(); 8].map(|()| scope.spawn(ask));
        asked.map(|asked| asked.join())
    });
    let mut wakes = Vec::new();
    for asked in given {
        wakes.extend(asked.map_err(|_| "a caller panicked")??);
    }
    assert_eq!(wakes.len(), 1);
    let prompt = slots.reserve(&session)?;
    drop(wakes);
    assert!(slots.reserve_if_idle(&session)?.is_none());
    // Its settlement still owns the Session once the prompt itself is gone.
    let settling = prompt.completion();
    drop(prompt);
    assert!(slots.reserve_if_idle(&session)?.is_none());
    drop(settling);
    assert!(slots.reserve_if_idle(&session)?.is_some());
    Ok(())
}

#[tokio::test]
async fn a_session_bounds_running_work_while_a_burst_waits_and_cancelled_waiters_never_restart(
) -> TestResult {
    let slots = WakeSlots::default();
    let session: SessionId = "ses_wake".parse()?;
    let other: SessionId = "ses_other".parse()?;
    let (shutdown, stopped) = watch::channel(false);
    let owner = slots
        .reserve(&session)?
        .enter(|| {}, stopped.clone())
        .await?
        .ok_or("owner was cancelled")?;
    let waiter = slots.reserve(&session)?;
    // Parked owners hold no running permit, so a burst is admitted rather
    // than refused at four; running work stays bounded at four.
    let held = (0..8)
        .map(|_| slots.reserve(&session))
        .collect::<Result<Vec<_>, _>>()?;
    let running = (0..PER_SESSION - 1)
        .map(|_| slots.reserve(&session))
        .collect::<Result<Vec<_>, _>>()?;
    for reservation in &running {
        reservation.take_capacity()?;
    }
    let overflow = slots.reserve(&session)?;
    assert!(
        overflow.take_capacity().is_err(),
        "running work exceeded the Session's running allowance"
    );
    drop(running);
    let _other = slots.reserve(&other)?;
    slots.cancel_waiters(&session);
    assert!(
        waiter.enter(|| {}, stopped.clone()).await?.is_none(),
        "interrupted waiter started a successor"
    );
    drop(held);
    // A new explicit input after interruption has fresh cancellation
    // custody, but still cannot overlap the old owner's principal guard.
    let replacement = slots.reserve(&session)?;
    let (parked_tx, accepted) = oneshot::channel();
    let (entered, release) = tokio::join!(
        replacement.enter(
            move || {
                let _ = parked_tx.send(());
            },
            stopped,
        ),
        async {
            accepted
                .await
                .map_err(|_| "waiter did not acknowledge admission")?;
            shutdown.send_replace(true);
            Ok::<(), &'static str>(())
        }
    );
    release?;
    assert!(
        entered?.is_none(),
        "shutdown waited for custody instead of cancelling immediately"
    );
    drop(owner);
    Ok(())
}

#[test]
fn cancel_waiters_does_not_hold_catalog_or_slot_locks_across_watch_notify() -> TestResult {
    let slots = Arc::new(WakeSlots::default());
    let first: SessionId = "ses_cancel_waiters_lock_a".parse()?;
    let other: SessionId = "ses_cancel_waiters_lock_b".parse()?;
    let reservation = slots.reserve(&first)?;
    let cancellation = reservation.cancellation();
    let read_guard = cancellation.borrow();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let slots_for_cancel = Arc::clone(&slots);
    let first_for_cancel = first.clone();
    let canceller = std::thread::spawn(move || {
        slots_for_cancel.cancel_waiters(&first_for_cancel);
        let _ = done_tx.send(());
    });
    let deadline = Instant::now() + Duration::from_secs(1);
    while Arc::strong_count(&reservation._cancel) < 2 {
        assert!(
            Instant::now() < deadline,
            "cancel_waiters did not upgrade waiter sender within 1s"
        );
        std::thread::yield_now();
    }
    let (probe_tx, probe_rx) = std::sync::mpsc::channel();
    let slots_for_probe = Arc::clone(&slots);
    let prober = std::thread::spawn(move || {
        let _ = probe_tx.send(slots_for_probe.reserve(&other).is_ok());
    });
    assert!(
        probe_rx
            .recv_timeout(Duration::from_secs(1))
            .is_ok_and(|ok| ok),
        "cancel_waiters held the global WakeSlots catalog lock while blocked on watch write"
    );
    let (drop_tx, drop_rx) = std::sync::mpsc::channel();
    let dropper = std::thread::spawn(move || {
        drop(reservation);
        let _ = drop_tx.send(());
    });
    assert!(
        drop_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
        "cancel_waiters held Slot::state while blocked on watch write"
    );
    drop(read_guard);
    assert!(
        done_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
        "cancel_waiters did not complete after watch read guard dropped"
    );
    assert!(*cancellation.borrow());
    prober.join().map_err(|_| "prober thread panicked")?;
    dropper.join().map_err(|_| "dropper thread panicked")?;
    canceller.join().map_err(|_| "canceller thread panicked")?;
    Ok(())
}
