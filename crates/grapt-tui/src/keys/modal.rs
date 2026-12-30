//! Modal, permission, palette, usage-hub, and picker key routing.
use super::draft;
use crate::{
    backend::{Backend, Command, SendError},
    send,
    ui::Ui,
};
use crossterm::event::{self, KeyCode, KeyModifiers};

pub(super) fn permission_key(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
    now: std::time::Duration,
    ask: grapt_client::PermissionAsk,
) {
    if ui.permissions.edit().details_key(key.code) {
        return;
    }
    if !ui.permissions.permission_input.ready(now)
        || key.kind != event::KeyEventKind::Press
        || !key.modifiers.is_empty()
    {
        return;
    }
    let choice = match key.code {
        KeyCode::Char('y' | 'o') => Some(grapt_client::wire::PermissionReplyChoice::Once),
        KeyCode::Char('n' | 'r') => Some(grapt_client::wire::PermissionReplyChoice::Reject),
        KeyCode::Char('s') => Some(grapt_client::wire::PermissionReplyChoice::Session),
        KeyCode::Char('a') if ask.allow_always => {
            Some(grapt_client::wire::PermissionReplyChoice::Always)
        }
        _ => None,
    };
    if let Some(choice) = choice {
        ui.permissions.edit().permission_scroll = 0;
        ui.status = match send(backend, Command::Reply(ask, choice)) {
            Ok(()) => "Sending permission reply…".into(),
            Err(error) => error.to_string(),
        };
    }
}

/// Routes a key to the open command palette; `Some` closes it with a choice.
pub(crate) fn palette_key(
    key: event::KeyEvent,
    action: Option<crate::actions::Action>,
    ui: &mut Ui,
) -> Option<crate::command_palette::Target> {
    use crate::{actions::Action, command_palette::Target, ui::ActiveModal};
    let open = ui
        .modal
        .take_if(|modal| matches!(modal, ActiveModal::Palette(_)));
    let Some(ActiveModal::Palette(mut picker)) = open else {
        return None;
    };
    if key.code == KeyCode::Esc || action == Some(Action::Palette) {
        return None;
    }
    if action == Some(Action::Help) {
        return Some(Target::Action(Action::Help));
    }
    let rows = ui.palette_entries(picker.query());
    let target = picker.key(key, &rows);
    if target.is_none() {
        ui.modal = Some(ActiveModal::Palette(picker));
    }
    target
}

/// Route a key to the open usage hub; `true` when it owned the key.
fn usage_key(key: event::KeyEvent, ui: &mut Ui) -> bool {
    let Some(crate::ui::ActiveModal::Usage(mut pane)) = ui
        .modal
        .take_if(|modal| matches!(modal, crate::ui::ActiveModal::Usage(_)))
    else {
        return false;
    };
    match pane.key(key) {
        crate::usage::Outcome::Close => return true,
        crate::usage::Outcome::Kept => {}
        crate::usage::Outcome::Config(key) => {
            crate::ui_ops::settings::edit(key, &mut pane.config, ui);
        }
    }
    ui.modal = Some(crate::ui::ActiveModal::Usage(pane));
    true
}

/// Send the decision a key or a click made on a question, if it made one.
fn send_answer(request: Option<crate::forms::Request>, ui: &mut Ui, backend: &Backend) {
    if let Some(Err(error)) = request.map(|request| send(backend, Command::Form(request))) {
        ui.forms.send_failed(error.to_string());
    }
}

/// Send the decision the last click on the question card made, if any.
pub(crate) fn send_clicked(ui: &mut Ui, backend: &Backend) {
    let request = ui.forms.take_clicked();
    send_answer(request, ui, backend);
}

pub(super) fn modal_key(
    key: event::KeyEvent,
    action: Option<crate::actions::Action>,
    ui: &mut Ui,
    backend: &Backend,
    now: std::time::Duration,
) -> Result<Option<bool>, SendError> {
    if matches!(ui.modal, Some(crate::ui::ActiveModal::Palette(_))) {
        ui.clipboard.reset();
        if let Some(target) = palette_key(key, action, ui) {
            match target {
                crate::command_palette::Target::Action(action) => {
                    return Ok(Some(crate::actions::activate(action, ui, backend)))
                }
                crate::command_palette::Target::Command(command) => {
                    crate::actions::dismiss_views(ui);
                    crate::actions::stage(&command, ui);
                }
            }
        }
        return Ok(Some(false));
    }
    if let Some(crate::ui::ActiveModal::Shortcuts(pane)) = &mut ui.modal {
        if pane.key(key) {
            ui.modal = None;
        }
        return Ok(Some(false));
    }
    if matches!(ui.modal, Some(crate::ui::ActiveModal::Settings(_))) {
        crate::ui_ops::settings::key(key, ui);
        return Ok(Some(false));
    }
    if !ui.forms.focused {
        if let Some(
            action @ (crate::actions::Action::Palette
            | crate::actions::Action::Help
            | crate::actions::Action::SessionSlot(_)),
        ) = action
        {
            return Ok(Some(crate::actions::activate(action, ui, backend)));
        }
    }
    if let Some(crate::ui::ActiveModal::Grants(pane)) = &mut ui.modal {
        if key.code == KeyCode::Esc {
            ui.modal = None;
        } else if let Some(action) = pane.key(key.code) {
            match action {
                crate::grants::Action::Revoke(request) => {
                    if let Err(error) = send(backend, Command::RevokeGrant(request)) {
                        pane.retry();
                        ui.status = error.to_string();
                    }
                }
                crate::grants::Action::SelectMode(args) => {
                    let cmd = format!("/permissions {args}");
                    match send(backend, Command::Submit(cmd)) {
                        Ok(()) => {
                            ui.modal = None;
                            ui.status = format!("Switching permission mode ({args})…");
                        }
                        Err(error) => {
                            pane.retry();
                            ui.status = error.to_string();
                        }
                    }
                }
            }
        }
        return Ok(Some(false));
    }
    if let Some(outcome) = crate::ui_ops::crew::key(key, ui, backend) {
        return Ok(Some(outcome));
    }
    if usage_key(key, ui) {
        return Ok(Some(false));
    }
    if let Some(crate::ui::ActiveModal::Command { pane, .. }) = &mut ui.modal {
        if pane.key(key.code) {
            ui.modal = None;
        }
        return Ok(Some(false));
    }
    if let Some(outcome) = picker_key(key, ui, backend, now)? {
        return Ok(Some(outcome));
    }
    if action == Some(crate::actions::Action::Questions) {
        return crate::actions::run(crate::actions::Action::Questions, ui, backend).map(Some);
    }
    if ui.forms.focused {
        let request = ui.forms.key(key);
        send_answer(request, ui, backend);
        return Ok(Some(false));
    }
    Ok(None)
}

/// Run a checkpoint's command as if typed: it completes into the composer,
/// so a rewind's reopened prompt lands there. A draft the user is writing
/// is never displaced, and nothing is touched while another submission or
/// the launch is still settling.
fn run_checkpoint(ui: &mut Ui, backend: &Backend, outcome: crate::checkpoints::Outcome) {
    let crate::checkpoints::Outcome::Run {
        command,
        shown,
        next,
    } = outcome
    else {
        return;
    };
    if !draft(ui).is_empty() || ui.input.images.len() > 0 {
        ui.status =
            "Keep or clear the current draft before returning to a checkpoint; nothing changed"
                .into();
        return;
    }
    if ui.input.pending.is_some()
        || ui.input.sending.busy()
        || !ui.launch.readiness.can_submit()
        || ui.quit.waiting()
    {
        ui.status =
            "Wait for the current submission before returning to a checkpoint; nothing changed"
                .into();
        return;
    }
    ui.input.insert(&command);
    match shown {
        Some(shown) => {
            let rewind = crate::checkpoints::Rewind {
                text: command,
                shown,
            };
            if crate::ui_ops::sending::checkpoint(ui, backend, rewind) {
                ui.session.edit().checkpoint_next = next;
            }
        }
        None => crate::ui_ops::sending::enter(ui, backend, command),
    }
}

/// A chooser acts only on a plain key press: a release, a repeat, or a
/// chord with Ctrl, Alt or another modifier never confirms a choice.
fn plain_press(key: &event::KeyEvent) -> bool {
    key.kind == event::KeyEventKind::Press
        && (key.modifiers - event::KeyModifiers::SHIFT).is_empty()
}

fn picker_key(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
    now: std::time::Duration,
) -> Result<Option<bool>, SendError> {
    if let Some(crate::ui::ActiveModal::Checkpoints(picker)) = &mut ui.modal {
        if !plain_press(&key) {
            return Ok(Some(false));
        }
        match picker.key(key.code) {
            crate::checkpoints::Outcome::Stay => {}
            crate::checkpoints::Outcome::Close => ui.modal = None,
            outcome @ crate::checkpoints::Outcome::Run { .. } => {
                ui.modal = None;
                run_checkpoint(ui, backend, outcome);
            }
        }
        return Ok(Some(false));
    }
    if let Some(crate::ui::ActiveModal::Agents(picker)) = &mut ui.modal {
        if !picker.pending {
            match key.code {
                KeyCode::Esc => ui.modal = None,
                KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                    picker.clear_filter();
                }
                KeyCode::Enter => {
                    if let Some(agent) = picker.selected().cloned() {
                        match send(backend, Command::ChooseAgent(agent)) {
                            Ok(()) => picker.pending = true,
                            Err(error) => ui.status = error.to_string(),
                        }
                    }
                }
                _ if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    picker.key(key.code);
                }
                _ => {}
            }
        }
        return Ok(Some(false));
    }
    if let Some(crate::ui::ActiveModal::Models(picker)) = &mut ui.modal {
        if picker.pending {
            return Ok(Some(false));
        }
        match key.code {
            KeyCode::Esc => ui.modal = None,
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => picker.clear_filter(),
            KeyCode::Enter => {
                if let Some(model) = picker.selected().cloned() {
                    if !model.enabled {
                        ui.status = "This model is disabled".into();
                    } else {
                        match send(backend, Command::Model(model)) {
                            Ok(()) => {
                                picker.pending = true;
                                ui.status = "Selecting model…".into();
                            }
                            Err(error) => ui.status = error.to_string(),
                        }
                    }
                }
            }
            _ if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                picker.key(key.code)
            }
            _ => {}
        }
        return Ok(Some(false));
    }
    if let Some(crate::ui::ActiveModal::Projects(picker)) = &mut ui.modal {
        match key.code {
            KeyCode::Esc => ui.modal = None,
            KeyCode::Enter => {
                let choice = picker.choose(&ui.workspace.stateengine);
                crate::ui_ops::projects::open(ui, backend, choice);
            }
            _ if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                picker.key(key.code, &ui.workspace.stateengine)
            }
            _ => {}
        }
        return Ok(Some(false));
    }
    if matches!(ui.modal, Some(crate::ui::ActiveModal::Sessions(_))) {
        return Ok(Some(crate::ui_ops::sessions::handle(key, ui, backend, now)));
    }
    Ok(None)
}
