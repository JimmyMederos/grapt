use crate::{
    backend::{Backend, Command},
    sessions::{Message, Picker, Request},
    ui::{ActiveModal, Ui},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::time::Duration;

pub fn poll_search(ui: &mut Ui, backend: &Backend, now: Duration) -> bool {
    let Some(ActiveModal::Sessions(picker)) = &mut ui.modal else {
        return false;
    };
    match picker.poll_search_with(now, |query| {
        crate::backend::send(backend, Command::SessionSearch(query))
    }) {
        Ok(()) => false,
        Err(error) => {
            ui.status = error.to_string();
            true
        }
    }
}

fn handle_edit(key: KeyEvent, picker: &mut Picker, ui: &mut Ui, backend: &Backend) {
    if key.code == KeyCode::Enter
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT)
    {
        if let Some(request) = picker.confirm_edit() {
            match crate::backend::send(backend, Command::ManageSession(request.clone())) {
                Ok(()) => picker.begin_pending(request),
                Err(error) => ui.status = error.to_string(),
            }
        } else {
            ui.status = "Enter a session title".into();
        }
    } else {
        picker.edit_key(key);
    }
}

pub fn handle(key: KeyEvent, ui: &mut Ui, backend: &Backend, now: Duration) -> bool {
    let Some(ActiveModal::Sessions(mut picker)) = ui.modal.take() else {
        return false;
    };
    if picker.is_pending() {
        if key.code != KeyCode::Esc {
            ui.modal = Some(ActiveModal::Sessions(picker));
        }
        return false;
    }
    if key.code == KeyCode::Esc {
        if picker.cancel_edit() {
            ui.modal = Some(ActiveModal::Sessions(picker));
        }
        return false;
    }
    if picker.has_edit() {
        handle_edit(key, &mut picker, ui, backend);
        ui.modal = Some(ActiveModal::Sessions(picker));
        return false;
    }
    let selected = picker
        .selected(&ui.session.agents, &ui.session.session_pins)
        .cloned();
    let previous_query = picker.query().to_owned();
    match key.code {
        KeyCode::Char('b') if key.modifiers == KeyModifiers::CONTROL => {
            if let Some(id) = selected {
                if let Err(error) = ui.session.edit().session_pins.toggle(id) {
                    ui.status = error.to_string();
                }
            }
        }
        KeyCode::Char('g') if key.modifiers == KeyModifiers::CONTROL => {
            picker.toggle_group();
        }
        KeyCode::Char('r' | 'd') if key.modifiers == KeyModifiers::CONTROL => {
            if let Some(id) = selected {
                if key.code == KeyCode::Char('r') {
                    picker.begin_rename(id, &ui.session.agents, &ui.session.session_pins);
                } else {
                    picker.begin_delete(id);
                }
            }
        }
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
            picker.clear_filter(&ui.session.agents, &ui.session.session_pins)
        }
        KeyCode::Enter => {
            if let Some(id) = selected {
                match crate::ui_ops::views::select_view(ui, backend, id) {
                    Ok(()) => {
                        ui.navigation.reset();
                        return false;
                    }
                    Err(error) => ui.status = error.to_string(),
                }
            } else {
                ui.status = "Selected session is no longer available".into();
            }
        }
        _ if !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            picker.key(key.code, &ui.session.agents, &ui.session.session_pins)
        }
        _ => {}
    }
    if picker.query() != previous_query {
        picker.schedule(now);
    }
    ui.modal = Some(ActiveModal::Sessions(picker));
    false
}

pub fn session_message(ui: &mut Ui, message: Message) {
    match message {
        Message::Unavailable { id } => {
            ui.session.edit().agents.retain(|row| row.row.id != id);
            ui.views.forget(&id);
            if let Some(ActiveModal::Sessions(picker)) = &mut ui.modal {
                picker.remove_unavailable(&id, &ui.session.agents, &ui.session.session_pins);
            }
            ui.status = match ui.session.edit().session_pins.remove(&id) {
                Ok(()) => "Session no longer available".into(),
                Err(error) => format!("Session no longer available; {error}"),
            };
        }
        Message::Search(search) => {
            if let Some(ActiveModal::Sessions(picker)) = &mut ui.modal {
                picker.accept_search(search, &ui.session.agents, &ui.session.session_pins);
            }
        }
        Message::Managed {
            request,
            result,
            refresh_error,
        } => {
            if let (Request::Delete { id }, Ok(())) = (&request, &result) {
                ui.session.edit().agents.retain(|row| &row.row.id != id);
            }
            if let Some(ActiveModal::Sessions(picker)) = &mut ui.modal {
                picker.settle_managed(
                    &request,
                    result.is_ok(),
                    &ui.session.agents,
                    &ui.session.session_pins,
                );
            }
            ui.status = match result {
                Ok(()) => match &request {
                    Request::Rename { .. } => "Session renamed".into(),
                    Request::Delete { id } => {
                        ui.views.forget(id);
                        match ui.session.edit().session_pins.remove(id) {
                            Ok(()) => "Session deleted".into(),
                            Err(error) => format!("Session deleted; {error}"),
                        }
                    }
                },
                Err(error) => format!(
                    "Session unchanged or unconfirmed: {}",
                    crate::transcript::markdown::literal(&error.to_string())
                ),
            };
            if let Some(error) = refresh_error {
                ui.status.push_str(&format!(
                    "; list refresh failed: {}",
                    crate::transcript::markdown::literal(&error.to_string())
                ));
            }
        }
    }
}
