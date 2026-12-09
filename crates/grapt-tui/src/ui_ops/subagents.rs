use crate::backend::{send, Backend, Command};
use crate::subagents::{family, running, Action};
use crate::ui::Ui;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The one action path for keys and mouse clicks.
pub fn perform(ui: &mut Ui, backend: &Backend, action: Action) {
    let result = match action {
        Action::View(id) => crate::ui_ops::views::select_view(ui, backend, id),
        Action::Interrupt(id) => send(backend, Command::InterruptSession(id)),
    };
    if let Err(error) = result {
        ui.status = error.to_string();
    }
}

/// Alt+Down enters the switcher; then Up/Down move, Enter views, Ctrl+D interrupts
/// the targeted running member and Esc returns to main. Other keys leave focus.
pub fn key(key: KeyEvent, ui: &mut Ui, backend: &Backend) -> bool {
    let members = ui.switcher.members(&ui.agents);
    if key.code == KeyCode::Esc
        && family(&ui.agents)
            .iter()
            .any(|agent| agent.current && agent.row.parent.is_some())
    {
        ui.switcher.focus = None;
        if let Some(main) = members.first() {
            perform(ui, backend, Action::View(main.row.id.clone()));
        }
        return true;
    }
    if key.code == KeyCode::Down && key.modifiers.contains(KeyModifiers::ALT) {
        if members.len() > 1 {
            ui.switcher.focus = members.iter().position(|agent| agent.current).or(Some(0));
        }
        return members.len() > 1;
    }
    let Some(index) = ui.switcher.focus else {
        return false;
    };
    let target = members.get(index);
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Up if !control => ui.switcher.focus = Some(index.saturating_sub(1)),
        KeyCode::Down if !control => {
            ui.switcher.focus = Some((index + 1).min(members.len().saturating_sub(1)))
        }
        KeyCode::Enter => {
            if let Some(agent) = target {
                perform(ui, backend, Action::View(agent.row.id.clone()));
            }
        }
        KeyCode::Char('d') if control => {
            if let Some(agent) = target.filter(|a| a.row.parent.is_some() && running(&a.status)) {
                perform(ui, backend, Action::Interrupt(agent.row.id.clone()));
            }
        }
        KeyCode::Esc => {
            ui.switcher.focus = None;
            if let Some(main) = members.first() {
                perform(ui, backend, Action::View(main.row.id.clone()));
            }
        }
        _ => {
            ui.switcher.focus = None;
            return false;
        }
    }
    true
}
