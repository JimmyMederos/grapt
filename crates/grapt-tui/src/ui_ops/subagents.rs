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

/// Sheet 7 agent navigation:
/// - `Alt+Down` opens the All Agents pop-up above the prompt box.
/// - `Alt+Left` / `Alt+Right` switch between lead and helpers directly.
/// - Inside the pop-up: `Up`/`Down` move, `Enter` opens & closes, `x` or `Ctrl+D`
///   stops a running helper, `Esc` closes without leaving the current view.
/// - Outside the pop-up, while viewing a helper: `Esc` returns to the lead agent.
pub fn key(key: KeyEvent, ui: &mut Ui, backend: &Backend) -> bool {
    let all = family(&ui.agents);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let control = key.modifiers.contains(KeyModifiers::CONTROL);

    if alt && matches!(key.code, KeyCode::Left | KeyCode::Right) && all.len() > 1 {
        let cur = all.iter().position(|a| a.current).unwrap_or(0);
        let next = if key.code == KeyCode::Left {
            (cur + all.len() - 1) % all.len()
        } else {
            (cur + 1) % all.len()
        };
        ui.switcher.focus = None;
        perform(ui, backend, Action::View(all[next].row.id.clone()));
        return true;
    }

    if key.code == KeyCode::Down && alt {
        if all.len() > 1 {
            ui.switcher.focus = all.iter().position(|agent| agent.current).or(Some(0));
            return true;
        }
        return false;
    }

    if let Some(index) = ui.switcher.focus {
        let target = all.get(index);
        match key.code {
            KeyCode::Up if !control => ui.switcher.focus = Some(index.saturating_sub(1)),
            KeyCode::Down if !control => {
                ui.switcher.focus = Some((index + 1).min(all.len().saturating_sub(1)))
            }
            KeyCode::Enter => {
                ui.switcher.focus = None;
                if let Some(agent) = target {
                    perform(ui, backend, Action::View(agent.row.id.clone()));
                }
            }
            KeyCode::Char('x') if !control && !alt => {
                if let Some(agent) = target.filter(|a| a.row.parent.is_some() && running(&a.status))
                {
                    perform(ui, backend, Action::Interrupt(agent.row.id.clone()));
                }
            }
            KeyCode::Char('d') if control => {
                if let Some(agent) = target.filter(|a| a.row.parent.is_some() && running(&a.status))
                {
                    perform(ui, backend, Action::Interrupt(agent.row.id.clone()));
                }
            }
            KeyCode::Esc => {
                ui.switcher.focus = None;
            }
            _ => {
                ui.switcher.focus = None;
                return false;
            }
        }
        return true;
    }

    if key.code == KeyCode::Esc
        && all
            .iter()
            .any(|agent| agent.current && agent.row.parent.is_some())
    {
        if let Some(lead) = all.first() {
            perform(ui, backend, Action::View(lead.row.id.clone()));
        }
        return true;
    }
    false
}
