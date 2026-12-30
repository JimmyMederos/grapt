//! Input routing keeps overlays separate from draft edits and service commands.
use crate::{
    backend::{Backend, Command, SendError},
    send,
    ui::Ui,
};
use crossterm::event::{self, KeyCode, KeyModifiers};

mod composer;
pub(crate) mod modal;

#[cfg(test)]
pub(crate) use modal::palette_key;
pub(super) fn edits_composer(key: event::KeyEvent) -> bool {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return false;
    }
    match key.code {
        KeyCode::Char(_)
        | KeyCode::Backspace
        | KeyCode::Delete
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Up
        | KeyCode::Down
        | KeyCode::Home
        | KeyCode::End => true,
        KeyCode::Enter => key.modifiers.contains(KeyModifiers::SHIFT),
        _ => false,
    }
}

pub(super) use crate::ui::draft;
pub(super) use crate::ui_ops::paste::paste;

#[cfg(test)]
pub(super) fn handle_key(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
) -> Result<bool, SendError> {
    handle_at(key, ui, backend, std::time::Duration::ZERO)
}

pub(super) fn handle_at(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
    now: std::time::Duration,
) -> Result<bool, SendError> {
    // Any deliberate key disarms automatic launch; cursor edits and navigation
    // keep ownership even when their text happens to remain unchanged.
    if !ui.connect.visible()
        && key.code == KeyCode::Char('o')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(
            ui.launch.readiness,
            crate::launch::Readiness::Paused | crate::launch::Readiness::Unresolved
        )
    {
        match send(backend, Command::StartupRead) {
            Ok(()) => {
                ui.launch.readiness = crate::launch::Readiness::Connecting;
                ui.status = "Restoring saved Session choices…".into();
            }
            Err(error) => ui.status = error.to_string(),
        }
        return Ok(false);
    }
    ui.launch.cancel();
    // Scrolling a result is not acknowledgment of its paired safety notice.
    if !matches!(ui.modal, Some(crate::ui::ActiveModal::Command { .. })) {
        ui.notices.update(crate::ui::Notices::dismiss);
    }
    if ui.permissions.permission.is_none() && ui.connect.visible() {
        if key.code == KeyCode::Char('y') && key.modifiers == KeyModifiers::CONTROL {
            if let Some(url) = ui.connect.url() {
                ui.clipboard.request(crate::clipboard::Action::Copy(url));
            }
        } else if key.code == KeyCode::Char('v') && key.modifiers == KeyModifiers::CONTROL {
            ui.clipboard.request(crate::clipboard::Action::Paste);
        } else {
            ui.clipboard.reset();
            ui.connect.key(key);
        }
        return Ok(false);
    }
    if crate::actions::key(key) == Some(crate::actions::Action::Connect) {
        return crate::actions::run(crate::actions::Action::Connect, ui, backend);
    }
    if let Some(ask) = ui.permissions.permission.clone() {
        modal::permission_key(key, ui, backend, now, ask);
        return Ok(false);
    }
    let context = crate::ui_ops::keybindings::context(ui);
    if context == crate::keybindings::Context::Questions
        && key.code == KeyCode::F(6)
        && key.modifiers.is_empty()
    {
        return crate::actions::run(crate::actions::Action::Questions, ui, backend);
    }
    let action = match ui.chords.advance(key, &ui.bindings, context, now) {
        crate::keybindings::Match::Pass => None,
        crate::keybindings::Match::Consumed => return Ok(false),
        crate::keybindings::Match::Action(action) => Some(action),
    };
    if let Some(outcome) = modal::modal_key(key, action, ui, backend, now)? {
        return Ok(outcome);
    }
    if let Some(action) = action {
        return Ok(crate::actions::activate(action, ui, backend));
    }
    if let Some(outcome) = composer::composer_overlay_key(key, ui, backend) {
        return outcome;
    }
    composer::edit_or_navigate(key, ui, backend)
}

pub(super) fn history_request(
    ui: &mut Ui,
    backend: &Backend,
    movement: grapt_client::client::HistoryMove,
) {
    match crate::backend::send_tracked(backend, Command::Browse(movement)) {
        Ok(id) => ui.navigation.sent(id),
        Err(error) => {
            ui.navigation.failed();
            ui.status = error.to_string();
        }
    }
}
