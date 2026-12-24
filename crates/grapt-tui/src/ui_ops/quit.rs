use crate::backend::{request_quit, send, Backend, Command, QuitError, SendError};
use crate::quit::Quit;
use crate::ui::{self, Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::time::Duration;

pub fn request(quit: &mut Quit, backend: &Backend, now: Duration) -> Result<(), SendError> {
    quit.request_with(now, |reply| request_quit(backend, reply))
}

pub fn close_console(quit: &mut Quit, backend: &Backend, now: Duration) {
    quit.close_console_with(now, |reply| request_quit(backend, reply));
}

pub fn poll(quit: &mut Quit, backend: &Backend, now: Duration) -> Option<Result<(), QuitError>> {
    quit.poll_with(now, |reply| request_quit(backend, reply))
}

pub fn console_interrupt(ui: &mut Ui, backend: &Backend, now: Duration) {
    ui.quit.disarm();
    let event = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let _ = key(event, ui, backend, now);
}

/// Consume Ctrl+C before overlay routing. Repeat events never confirm a quit.
/// While a quit waits on its stop, or after its stop could not be sent, one
/// more Ctrl+C leaves at once.
pub fn key(key: KeyEvent, ui: &mut Ui, backend: &Backend, now: Duration) -> Option<bool> {
    let control_c = matches!(key.code, KeyCode::Char('c' | 'C'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT);
    if control_c && key.kind == KeyEventKind::Press && ui.quit.can_force() {
        ui.quit.force(now);
        return Some(false);
    }
    if ui.quit.waiting() {
        return Some(false);
    }
    if !control_c {
        ui.quit.disarm();
        return None;
    }
    if key.kind != KeyEventKind::Press {
        return Some(false);
    }
    // With text selected, Ctrl+C copies it instead of clearing or stopping.
    // A selection copy-on-select already copied is only ended, and a running
    // turn is still stopped by that same press.
    if !ui.input_owned() {
        use crate::ui_ops::clipboard::{copy_selection, SelectionCopy};
        let stopping = ui.session.stoppable() || ui.input.pending.is_some();
        match copy_selection(ui) {
            SelectionCopy::Copied => {
                ui.quit.disarm();
                return Some(false);
            }
            SelectionCopy::Dismissed if !stopping => {
                ui.quit.disarm();
                return Some(false);
            }
            SelectionCopy::Dismissed | SelectionCopy::Absent => {}
        }
    }
    if ui.connect.visible() {
        ui.clipboard.reset();
        let busy = !ui.connect.accepts_input();
        ui.connect
            .key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        // A busy screen may never answer its cancellation, so Ctrl+C still
        // arms a quit there, and the next one leaves.
        return Some(busy && ui.quit.confirm_or_arm(now));
    }
    if matches!(
        ui.modal,
        Some(crate::ui::ActiveModal::Palette(_)) | Some(crate::ui::ActiveModal::Settings(_))
    ) {
        ui.modal = None;
        ui.clipboard.reset();
        return Some(false);
    }
    ui.launch.cancel();
    if ui.quit.confirm_or_arm(now) {
        return Some(true);
    }
    if ui.views.loading() {
        return Some(false);
    }
    if ui.session.stoppable() || ui.input.pending.is_some() {
        ui.input.followups.pause();
        if let Err(error) = send(
            backend,
            Command::Interrupt(ui.session.live_execution.clone()),
        ) {
            ui.status = error.to_string();
        }
    } else {
        ui.input.recall.cancel(&mut ui.input.composer);
        if !ui::draft(ui).is_empty() {
            ui.input.composer.replace("");
            ui.input.vim.settle(&mut ui.input.composer);
            ui.input.recall.edited();
        }
    }
    Some(false)
}
