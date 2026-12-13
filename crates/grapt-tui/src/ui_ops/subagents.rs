use crate::backend::Backend;
use crate::subagents::{family, Action};
use crate::ui::Ui;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The one action path for keys and mouse clicks.
pub fn perform(ui: &mut Ui, backend: &Backend, action: Action) {
    let result = match action {
        Action::View(id) => {
            // Choosing a local agent leaves a viewed seat for it.
            crate::subagents::seat_view::close(ui, backend);
            crate::ui_ops::views::select_view(ui, backend, id)
        }
        Action::Hub => {
            crate::ui_ops::crew::open(ui, crate::crew::View::All);
            Ok(())
        }
    };
    if let Err(error) = result {
        ui.status = error.to_string();
    }
}

/// Sheet 7 agent navigation:
/// - `Alt+Down` opens the Agents hub on All.
/// - `Alt+Left` / `Alt+Right` switch between lead and helpers directly.
/// - While viewing a helper: `Esc` returns to the lead agent.
pub fn key(key: KeyEvent, ui: &mut Ui, backend: &Backend) -> bool {
    let all = family(&ui.session.agents);
    let seats = crate::subagents::seats::shown(&ui.workspace.stateengine);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if alt && matches!(key.code, KeyCode::Left | KeyCode::Right) && all.len() > 1 {
        let cur = all.iter().position(|a| a.current).unwrap_or(0);
        let next = if key.code == KeyCode::Left {
            (cur + all.len() - 1) % all.len()
        } else {
            (cur + 1) % all.len()
        };
        perform(ui, backend, Action::View(all[next].row.id.clone()));
        return true;
    }

    if key.code == KeyCode::Down && alt {
        if all.len() > 1 || !seats.is_empty() {
            perform(ui, backend, Action::Hub);
            return true;
        }
        return false;
    }

    if key.code == KeyCode::Esc
        && crate::ui::draft(ui).is_empty()
        && crate::subagents::seat_view::close(ui, backend)
    {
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
