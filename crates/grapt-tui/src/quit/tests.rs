use super::*;
use crate::backend::{send, Backend, Command};
use crate::keys;
use crate::ui::Ui;
use crate::ui_ops::quit::{close_console, console_interrupt, key, poll, request};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A stop the service refused, as the backend answers a quit with it.
fn refused(reason: &'static str) -> crate::backend::QuitError {
    let refusal = grapt_client::ClientError::InvalidInput(reason);
    crate::backend::QuitError::Stop(crate::backend::StopError::Refused(std::sync::Arc::new(
        refusal,
    )))
}

/// The UI, its backend handle, the command intake, and the loop's wake: a
/// live worker holds both receivers.
fn fixture() -> (Ui, Backend, crate::Commands, mpsc::Receiver<()>) {
    let (backend, received, ready) = crate::test_support::backend();
    (Ui::new(false), backend, received, ready)
}

fn ctrl_c() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
}

#[test]
fn first_control_c_interrupts_running_work_even_behind_a_picker() -> TestResult {
    let (mut ui, backend, received, _ready) = fixture();
    ui.session_update(None, true);
    ui.modal = Some(crate::ui::ActiveModal::Sessions(
        crate::sessions::Picker::new(&[]),
    ));
    ui.input.composer.insert_str("keep this draft");
    assert_eq!(
        key(ctrl_c(), &mut ui, &backend, Duration::ZERO),
        Some(false)
    );
    assert!(matches!(received.try_recv()?, Command::Interrupt(_)));
    assert_eq!(keys::draft(&ui), "keep this draft");
    assert_eq!(ui.quit.hint(), Some(HINT));
    assert!(!ui.quit.waiting());
    Ok(())
}

/// Between turns, a command the last one left running is what a stop key
/// stops: neither key opens the session list, clears the draft or quits.
#[test]
fn a_stop_key_stops_the_command_an_idle_session_waits_for() -> TestResult {
    let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let waits = |ui: &mut Ui, waits| {
        let now = tokio::time::Instant::now();
        ui.session.set(|part| &mut part.waits_for_command, waits);
        ui.apply_forms_and_activity(None, None, Vec::new(), false, None, now);
    };
    for (vim, stop) in [(false, ctrl_c()), (false, escape), (true, escape)] {
        let (mut ui, backend, received, _ready) = fixture();
        if vim {
            ui.preferences.values.input_mode = crate::settings::InputMode::Vim;
        }
        ui.session_update(None, false);
        waits(&mut ui, true);
        ui.input.composer.insert_str("keep this draft");
        let label = ui.activity_label().ok_or("the wait is not shown")?;
        assert!(label.starts_with("Background command running"), "{label}");
        // Vim's first Esc leaves Insert mode.
        for _ in 0..=usize::from(vim) {
            if key(stop, &mut ui, &backend, Duration::ZERO).is_none() {
                keys::handle_key(stop, &mut ui, &backend)?;
            }
        }
        assert!(matches!(
            received.try_recv()?,
            Command::Interrupt(_) | Command::InterruptAndResume(_)
        ));
        assert!(received.try_recv().is_err());
        assert!(ui.modal.is_none());
        assert_eq!(keys::draft(&ui), "keep this draft");
        // Its end leaves nothing to stop, and the wait off the screen.
        waits(&mut ui, false);
        assert!(ui.activity_label().is_none());
    }
    Ok(())
}

#[test]
fn pending_submission_is_interrupted_before_running_status_arrives() -> TestResult {
    let (mut ui, backend, received, _ready) = fixture();
    ui.input.pending = Some("submitted before status".into());
    assert_eq!(
        key(ctrl_c(), &mut ui, &backend, Duration::ZERO),
        Some(false)
    );
    assert!(matches!(received.try_recv()?, Command::Interrupt(_)));
    assert_eq!(ui.input.pending.as_deref(), Some("submitted before status"));
    Ok(())
}

#[test]
fn idle_control_c_clears_multiline_text_without_submitting_and_keeps_undo() -> TestResult {
    let (mut ui, backend, received, _ready) = fixture();
    ui.input.composer.insert_str("keep 中文\nsecond line");
    assert_eq!(
        key(ctrl_c(), &mut ui, &backend, Duration::ZERO),
        Some(false)
    );
    assert!(keys::draft(&ui).is_empty());
    assert!(received.try_recv().is_err());
    assert!(ui.input.composer.undo());
    assert_eq!(keys::draft(&ui), "keep 中文\nsecond line");
    Ok(())
}

#[test]
fn idle_empty_hint_expires_and_only_a_fresh_second_press_confirms() {
    let (mut ui, backend, _, _ready) = fixture();
    assert_eq!(
        key(ctrl_c(), &mut ui, &backend, Duration::ZERO),
        Some(false)
    );
    assert_eq!(ui.quit.hint(), Some(HINT));
    assert!(!ui.quit.tick(Duration::from_millis(1499)));
    assert!(ui.quit.tick(CONFIRM));
    assert_eq!(ui.quit.hint(), None);
    assert_eq!(key(ctrl_c(), &mut ui, &backend, CONFIRM), Some(false));
    assert_eq!(
        key(
            ctrl_c(),
            &mut ui,
            &backend,
            CONFIRM + Duration::from_millis(1499)
        ),
        Some(true)
    );
}

#[test]
fn key_repeats_never_quit_and_other_keys_disarm_confirmation() {
    let (mut ui, backend, _, _ready) = fixture();
    key(ctrl_c(), &mut ui, &backend, Duration::ZERO);
    let mut repeated = ctrl_c();
    repeated.kind = KeyEventKind::Repeat;
    assert_eq!(
        key(repeated, &mut ui, &backend, Duration::from_millis(10)),
        Some(false)
    );
    assert_eq!(
        key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            &mut ui,
            &backend,
            Duration::from_millis(20)
        ),
        None
    );
    assert_eq!(ui.quit.hint(), None);
    assert_eq!(
        key(ctrl_c(), &mut ui, &backend, Duration::from_millis(30)),
        Some(false)
    );
}

/// A quit and a console close both wait for the interrupt acknowledgement and
/// take no new work meanwhile; a close takes not even Ctrl+C.
#[test]
fn quit_and_close_wait_for_the_interrupt_acknowledgement_and_block_new_input() -> TestResult {
    for closing in [false, true] {
        let (mut ui, backend, received, _ready) = fixture();
        if closing {
            close_console(&mut ui.quit, &backend, Duration::ZERO);
        } else {
            request(&mut ui.quit, &backend, Duration::ZERO)?;
        }
        let reply = backend.updates.take_quits().pop().ok_or("missing quit")?;
        assert!(poll(&mut ui.quit, &backend, Duration::from_millis(1)).is_none());
        let typed = [KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), ctrl_c()];
        let typed = typed[usize::from(closing)];
        assert_eq!(
            key(typed, &mut ui, &backend, Duration::from_millis(2)),
            Some(false)
        );
        assert!(ui.quit.waiting() && ui.quit.closing() == closing);
        assert!(received.try_recv().is_err());
        reply.try_send(Ok(()))?;
        let done = poll(&mut ui.quit, &backend, Duration::from_millis(3));
        assert!(matches!(done, Some(Ok(()))));
        assert_eq!(ui.quit.waiting(), closing);
    }
    Ok(())
}

#[test]
fn failed_lost_and_timed_out_stop_acknowledgements_keep_the_terminal_open() -> TestResult {
    let (mut ui, backend, _received, _ready) = fixture();
    request(&mut ui.quit, &backend, Duration::ZERO)?;
    let Some(reply) = backend.updates.take_quits().pop() else {
        return Err("missing quit".into());
    };
    reply.try_send(Err(refused("service unavailable")))?;
    let shown = poll(&mut ui.quit, &backend, Duration::ZERO);
    assert!(matches!(
        shown,
        Some(Err(crate::backend::QuitError::Stop(crate::backend::StopError::Refused(cause))))
            if *cause == grapt_client::ClientError::InvalidInput("service unavailable")
    ));
    request(&mut ui.quit, &backend, Duration::ZERO)?;
    let Some(reply) = backend.updates.take_quits().pop() else {
        return Err("missing quit".into());
    };
    drop(reply);
    assert!(matches!(
        poll(&mut ui.quit, &backend, Duration::ZERO),
        Some(Err(_))
    ));
    request(&mut ui.quit, &backend, Duration::ZERO)?;
    let Some(_reply) = backend.updates.take_quits().pop() else {
        return Err("missing quit".into());
    };
    assert!(matches!(
        poll(&mut ui.quit, &backend, STOP_TIMEOUT),
        Some(Err(_))
    ));
    assert!(!ui.quit.waiting());
    Ok(())
}

#[test]
fn other_control_chords_do_not_exit_or_detach() -> TestResult {
    for character in ['b', 'd', 'q', 'z', '\\'] {
        let (mut ui, backend, _received, _ready) = fixture();
        let event = KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL);
        assert_eq!(key(event, &mut ui, &backend, Duration::ZERO), None);
        assert!(!keys::handle_key(event, &mut ui, &backend)?);
    }
    Ok(())
}

#[test]
fn quit_behind_a_command_burst_is_accepted_once_and_arms_its_wait() -> TestResult {
    let (mut ui, backend, received, _ready) = fixture();
    crate::burst(&backend)?;
    request(&mut ui.quit, &backend, Duration::ZERO)?;
    assert!(ui.quit.waiting());
    assert!(crate::after_burst(&received)?.is_empty());
    assert_eq!(backend.updates.take_quits().len(), 1);
    Ok(())
}

#[test]
fn repeated_console_breaks_never_confirm_a_quit() -> TestResult {
    let (mut ui, backend, received, _ready) = fixture();
    ui.session_update(None, true);
    key(ctrl_c(), &mut ui, &backend, Duration::ZERO);
    for milliseconds in [10, 20] {
        console_interrupt(&mut ui, &backend, Duration::from_millis(milliseconds));
        assert!(!ui.quit.waiting());
        assert!(!ui.quit.closing());
    }
    for _ in 0..3 {
        assert!(matches!(received.try_recv()?, Command::Interrupt(_)));
    }
    assert!(received.try_recv().is_err());
    Ok(())
}

/// Whatever the service does with it, a console close ends in an error within
/// its grace: rejected, lost, or never answered, even behind a full command
/// queue. A repeated signal never extends the deadline.
#[test]
fn a_console_close_ends_in_an_error_within_its_grace() -> TestResult {
    let late = CONSOLE_GRACE - Duration::from_millis(1);
    for case in 0..4 {
        let (mut ui, backend, received, _ready) = fixture();
        for _ in 0..if case == 3 { 16 } else { 0 } {
            crate::backend::send(&backend, Command::Models)?;
        }
        close_console(&mut ui.quit, &backend, Duration::ZERO);
        assert!(poll(&mut ui.quit, &backend, Duration::ZERO).is_none());
        let reply = backend.updates.take_quits().pop().ok_or("missing quit")?;
        let mut unanswered = None;
        match case {
            0 => reply.try_send(Err(refused("unavailable")))?,
            1 => drop(reply),
            _ => unanswered = Some(reply),
        }
        if case == 2 {
            close_console(&mut ui.quit, &backend, late);
            assert!(poll(&mut ui.quit, &backend, late).is_none());
            assert!(received.try_recv().is_err());
        }
        let end = [Duration::ZERO, CONSOLE_GRACE][usize::from(unanswered.is_some())];
        assert!(matches!(poll(&mut ui.quit, &backend, end), Some(Err(_))) && ui.quit.closing());
    }
    Ok(())
}

#[test]
fn console_close_retries_queue_pressure_without_resending_an_accepted_request() -> TestResult {
    let (mut ui, backend, received, _ready) = fixture();
    for _ in 0..16 {
        crate::backend::send(&backend, Command::Models)?;
    }
    close_console(&mut ui.quit, &backend, Duration::ZERO);
    assert!(poll(&mut ui.quit, &backend, Duration::ZERO).is_none());
    assert!(ui.quit.waiting());
    for _ in 0..16 {
        assert!(matches!(received.try_recv()?, Command::Models));
    }
    assert!(poll(&mut ui.quit, &backend, Duration::from_millis(1)).is_none());
    let Some(reply) = backend.updates.take_quits().pop() else {
        return Err("queue relief did not admit console interrupt".into());
    };
    assert!(poll(&mut ui.quit, &backend, Duration::from_millis(2)).is_none());
    assert!(received.try_recv().is_err());
    reply.try_send(Ok(()))?;
    assert!(matches!(
        poll(&mut ui.quit, &backend, Duration::from_millis(3)),
        Some(Ok(()))
    ));
    Ok(())
}

#[test]
fn console_close_bounds_an_already_pending_manual_quit_without_resending() -> TestResult {
    let (mut ui, backend, received, _ready) = fixture();
    request(&mut ui.quit, &backend, Duration::ZERO)?;
    let Some(_reply) = backend.updates.take_quits().pop() else {
        return Err("missing manual quit".into());
    };
    close_console(&mut ui.quit, &backend, Duration::from_secs(1));
    assert!(poll(&mut ui.quit, &backend, Duration::from_secs(1)).is_none());
    assert!(received.try_recv().is_err());
    assert!(matches!(
        poll(
            &mut ui.quit,
            &backend,
            Duration::from_secs(1) + CONSOLE_GRACE
        ),
        Some(Err(_))
    ));
    Ok(())
}

#[test]
fn disconnected_worker_allows_local_exit_only_after_unattached_startup_failure() -> TestResult {
    let (mut ui, backend, received, ready) = fixture();
    drop(received);
    drop(ready);
    let error = send(&backend, Command::Models)
        .err()
        .ok_or("dead worker accepted command")?;
    assert!(matches!(error, crate::backend::SendError::WorkerStopped));
    assert!(!error.to_string().contains("busy"));
    // A dead worker alone cannot establish that an active Session was stopped.
    ui.quit.backend_failed(false);
    assert!(request(&mut ui.quit, &backend, Duration::ZERO).is_err());
    assert!(!ui.quit.waiting());
    // The stop was never sent, so one more Ctrl+C leaves, unconfirmed.
    let forced = key(ctrl_c(), &mut ui, &backend, Duration::ZERO);
    let exit = poll(&mut ui.quit, &backend, Duration::ZERO);
    assert!(forced == Some(false) && matches!(exit, Some(Err(_))));
    ui.quit = Quit::default();
    ui.quit.backend_failed(true);
    assert_eq!(
        key(ctrl_c(), &mut ui, &backend, Duration::ZERO),
        Some(false)
    );
    assert_eq!(
        key(ctrl_c(), &mut ui, &backend, Duration::from_millis(1)),
        Some(true)
    );
    request(&mut ui.quit, &backend, Duration::from_millis(1))?;
    assert!(matches!(
        poll(&mut ui.quit, &backend, Duration::from_millis(1)),
        Some(Ok(()))
    ));
    // The command path uses the same local request without a double-press.
    request(&mut ui.quit, &backend, Duration::from_millis(2))?;
    assert!(matches!(
        poll(&mut ui.quit, &backend, Duration::from_millis(2)),
        Some(Ok(()))
    ));
    Ok(())
}

#[test]
fn a_queued_draft_waits_while_quit_does_and_resumes_when_it_is_refused() -> TestResult {
    let (mut ui, backend, received, _ready) = fixture();
    ui.input.pending = Some("in flight".into());
    crate::ui_ops::sending::enter(&mut ui, &backend, "queued behind it".into());
    request(&mut ui.quit, &backend, Duration::ZERO)?;
    let Some(reply) = backend.updates.take_quits().pop() else {
        return Err("missing quit".into());
    };
    ui.input.pending = None;
    assert!(!crate::ui_ops::sending::advance(&mut ui, &backend));
    assert!(
        received.try_recv().is_err(),
        "a queued draft was sent while quitting"
    );
    reply.try_send(Err(refused("stop refused")))?;
    assert!(matches!(
        poll(&mut ui.quit, &backend, Duration::from_millis(1)),
        Some(Err(_))
    ));
    assert!(crate::ui_ops::sending::advance(&mut ui, &backend));
    assert!(matches!(received.try_recv()?, Command::Submit(text) if text == "queued behind it"));
    Ok(())
}

#[test]
fn a_refused_stop_lets_the_next_control_c_leave_but_a_running_import_does_not() -> TestResult {
    for (answer, leaves) in [
        (refused("connection refused"), true),
        (crate::backend::QuitError::ImportRunning, false),
    ] {
        let (mut ui, backend, _received, _ready) = fixture();
        request(&mut ui.quit, &backend, Duration::ZERO)?;
        let Some(reply) = backend.updates.take_quits().pop() else {
            return Err("missing quit".into());
        };
        reply.try_send(Err(answer))?;
        assert!(matches!(
            poll(&mut ui.quit, &backend, Duration::ZERO),
            Some(Err(_))
        ));
        assert_eq!(ui.quit.can_force(), leaves);
        assert_eq!(
            key(ctrl_c(), &mut ui, &backend, Duration::ZERO),
            Some(false)
        );
        assert_eq!(ui.quit.closing(), leaves);
    }
    Ok(())
}
