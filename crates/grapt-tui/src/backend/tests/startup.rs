//! Startup attachment on the command lane: a held read holds neither the
//! loop nor a quit, and a retry asked while it runs starts no second one.
use crate::backend::tests::boundary_fixture::{until, Fixture, Result};
use crate::backend::{request_quit, Command};
use crate::launch::Readiness;
use grapt_client::{Operation, SessionOperation};
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn a_quit_is_answered_while_the_startup_attach_is_held() -> Result {
    let fixture = Fixture::holding(Operation::Session(SessionOperation::Get))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::Get))
    })?;
    // The loop waits between passes while the attach's read is held.
    until(|| fixture.backend.updates.pass_age().is_none())?;
    let (reply, received) = mpsc::sync_channel(1);
    request_quit(&fixture.backend, reply)?;
    received.recv_timeout(Duration::from_secs(2))??;
    Ok(())
}

#[test]
fn a_startup_read_asked_while_the_attach_runs_starts_no_second_one() -> Result {
    let fixture = Fixture::holding(Operation::Session(SessionOperation::Get))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::Get))
    })?;
    fixture.command(Command::StartupRead)?;
    fixture.command(Command::StartupRead)?;
    fixture.gate.release();
    fixture.take_until(|update| update.prompt_ready)?;
    // The quit barrier runs after both queued reads.
    fixture.barrier()?;
    assert_eq!(
        fixture
            .gate
            .calls(Operation::Session(SessionOperation::Get))?,
        1
    );
    Ok(())
}

/// Retries asked while a failing retry is held, by Ctrl+O or a provider
/// connecting, join it: the held attachment is the only one sent.
#[test]
fn retries_asked_while_a_failing_retry_runs_join_it() -> Result {
    let fixture = Fixture::paused()?;
    fixture.take_until(|update| update.startup == Readiness::Paused)?;
    let before = fixture
        .gate
        .calls(Operation::Session(SessionOperation::Get))?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Get))?;
    fixture.command(Command::StartupRead)?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::Get))
    })?;
    fixture.command(Command::StartupRead)?;
    fixture.backend.updates.request_refresh();
    let _ = fixture.backend.wake.try_send(());
    fixture.gate.release();
    until(|| fixture.backend.updates.intake() == 0)?;
    fixture.take_until(|update| update.startup == Readiness::Paused)?;
    fixture.barrier()?;
    assert_eq!(
        fixture
            .gate
            .calls(Operation::Session(SessionOperation::Get))?,
        before + 1
    );
    Ok(())
}

/// A launch whose subagent model reply was lost is not attached: startup
/// pauses rather than release the composer without it.
#[test]
fn a_lost_subagent_reply_keeps_the_launch_paused() -> Result {
    let fixture = Fixture::dropping(Operation::Session(SessionOperation::SubagentModelGet))?;
    let paused = fixture.take_until(|update| update.startup != Readiness::Connecting)?;
    assert_eq!(paused.startup, Readiness::Paused, "{}", paused.status);
    Ok(())
}

/// A Ctrl+O left in the intake behind a full set of held commands while a
/// failing retry runs still joins it once it is read.
#[test]
fn a_retry_asked_behind_a_full_hold_joins_the_running_one() -> Result {
    let fixture = Fixture::paused()?;
    fixture.take_until(|update| update.startup == Readiness::Paused)?;
    let before = fixture
        .gate
        .calls(Operation::Session(SessionOperation::Get))?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::Get))?;
    fixture.command(Command::StartupRead)?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::Get))
    })?;
    for _ in 0..16 {
        fixture.command(Command::Commands)?;
    }
    fixture.command(Command::StartupRead)?;
    fixture.gate.release();
    until(|| fixture.backend.updates.intake() == 0)?;
    // The stranded read, handled last, claims no attachment is running:
    // none is.
    until(|| {
        fixture.backend.updates.intake() == 0 && fixture.backend.updates.pass_age().is_none()
    })?;
    let settled = fixture.take_until(|update| update.startup == Readiness::Paused)?;
    assert!(
        !settled.status.contains("already running"),
        "{}",
        settled.status
    );
    fixture.barrier()?;
    assert_eq!(
        fixture
            .gate
            .calls(Operation::Session(SessionOperation::Get))?,
        before + 1
    );
    Ok(())
}

/// A provider refresh and a quit asked together, in whichever order the
/// loop reads them: no startup read is sent for the refresh.
#[test]
fn a_quit_asked_with_a_provider_refresh_sends_no_startup_read() -> Result {
    let fixture = Fixture::paused()?;
    fixture.take_until(|update| update.startup == Readiness::Paused)?;
    let lists = fixture
        .gate
        .calls(Operation::Session(SessionOperation::List))?;
    let gets = fixture
        .gate
        .calls(Operation::Session(SessionOperation::Get))?;
    // A held search keeps the lane busy, so neither request can start a
    // read before both are asked.
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::List))?;
    fixture.command(Command::SessionSearch("held".into()))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::List))
    })?;
    fixture.backend.updates.request_refresh();
    let (reply, received) = mpsc::sync_channel(1);
    request_quit(&fixture.backend, reply)?;
    received.recv_timeout(Duration::from_secs(2))??;
    fixture.gate.release();
    no_startup_read_follows(&fixture, lists + 1, gets)
}

/// No Session list or Session read beyond the counts given reaches the
/// local service within a window any started read would land in.
fn no_startup_read_follows(fixture: &Fixture, lists: usize, gets: usize) -> Result {
    let window = tokio::time::Instant::now();
    while window.elapsed() < Duration::from_millis(500) {
        assert_eq!(
            fixture
                .gate
                .calls(Operation::Session(SessionOperation::List))?,
            lists
        );
        assert_eq!(
            fixture
                .gate
                .calls(Operation::Session(SessionOperation::Get))?,
            gets
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// A provider retry waiting for the lane behind a held read is dropped by a
/// quit: once the read settles, no startup read follows.
#[test]
fn a_quit_drops_a_startup_attach_still_waiting_for_the_lane() -> Result {
    let fixture = Fixture::paused()?;
    fixture.take_until(|update| update.startup == Readiness::Paused)?;
    let lists = fixture
        .gate
        .calls(Operation::Session(SessionOperation::List))?;
    let gets = fixture
        .gate
        .calls(Operation::Session(SessionOperation::Get))?;
    fixture
        .gate
        .hold(Operation::Session(SessionOperation::List))?;
    fixture.command(Command::SessionSearch("held".into()))?;
    until(|| {
        fixture
            .gate
            .waiting(Operation::Session(SessionOperation::List))
    })?;
    fixture.backend.updates.request_refresh();
    let _ = fixture.backend.wake.try_send(());
    // The refresh was handled: its retry now waits for the lane.
    fixture.take_until(|update| update.status == "Retrying startup reads; draft editable")?;
    let (reply, received) = mpsc::sync_channel(1);
    request_quit(&fixture.backend, reply)?;
    received.recv_timeout(Duration::from_secs(2))??;
    fixture.gate.release();
    no_startup_read_follows(&fixture, lists + 1, gets)
}

/// A catalog or model read asked while startup is paused leaves the paused
/// note, which says why and how to retry.
#[test]
fn a_catalog_read_while_paused_keeps_the_paused_note() -> Result {
    let fixture = Fixture::paused()?;
    let paused = fixture.take_until(|update| update.startup == Readiness::Paused)?;
    fixture.command(Command::Models)?;
    fixture.command(Command::Commands)?;
    until(|| {
        fixture.backend.updates.intake() == 0 && fixture.backend.updates.pass_age().is_none()
    })?;
    fixture.barrier()?;
    let after = fixture.take_until(|_| true)?;
    assert_eq!(after.status, paused.status);
    Ok(())
}
