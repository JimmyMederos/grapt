use crate::backend::{send, Backend, Command};
use crate::subagents::{family, running, Action};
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
    let seats = crate::subagents::seats::shown(&ui.stateengine);
    let rows = all.len() + seats.len();
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let control = key.modifiers.contains(KeyModifiers::CONTROL);

    if alt && matches!(key.code, KeyCode::Left | KeyCode::Right) && all.len() > 1 {
        let cur = all.iter().position(|a| a.current).unwrap_or(0);
        let next = if key.code == KeyCode::Left {
            (cur + all.len() - 1) % all.len()
        } else {
            (cur + 1) % all.len()
        };
        ui.switcher.close();
        perform(ui, backend, Action::View(all[next].row.id.clone()));
        return true;
    }

    if key.code == KeyCode::Down && alt {
        if all.len() > 1 || !seats.is_empty() {
            let current = all.iter().position(|agent| agent.current).unwrap_or(0);
            ui.switcher.sync_seats(all.len(), &seats);
            ui.switcher.focus_row(all.len(), current);
            return true;
        }
        return false;
    }

    // StateEngine may have refreshed since the last frame: re-pin first.
    ui.switcher.sync_seats(all.len(), &seats);
    if let Some(index) = ui.switcher.focus {
        if let Some(seat) = index.checked_sub(all.len()).and_then(|i| seats.get(i)) {
            return seat_key(key, ui, backend, seat, (all.len(), rows));
        }
        let target = all.get(index);
        match key.code {
            KeyCode::Up if !control => ui.switcher.focus_row(all.len(), index.saturating_sub(1)),
            KeyCode::Down if !control => ui
                .switcher
                .focus_row(all.len(), (index + 1).min(rows.saturating_sub(1))),
            KeyCode::Enter => {
                ui.switcher.close();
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
                ui.switcher.close();
            }
            _ => {
                ui.switcher.close();
                return false;
            }
        }
        return true;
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

/// Keys on a StateEngine seat row of the pop-up: move, stop a live seat
/// with `x` pressed twice, and note that a seat's conversation is not
/// viewable here yet. `bounds` is the local family's length and all rows.
fn seat_key(
    key: KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
    seat: &crate::backend::stateengine::Seat,
    bounds: (usize, usize),
) -> bool {
    let (family_len, rows) = bounds;
    let index = ui.switcher.focus.unwrap_or(0);
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match key.code {
        KeyCode::Up if plain => ui.switcher.focus_row(family_len, index.saturating_sub(1)),
        KeyCode::Down if plain => ui
            .switcher
            .focus_row(family_len, (index + 1).min(rows.saturating_sub(1))),
        KeyCode::Enter => crate::subagents::seat_view::open(ui, backend, seat),
        KeyCode::Char('x') if plain => stop_seat(ui, backend, seat),
        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            stop_seat(ui, backend, seat)
        }
        KeyCode::Esc => {
            if ui.switcher.disarm() {
                ui.status = format!("Kept {} running", seat.name);
            } else {
                ui.switcher.close();
            }
        }
        _ => {
            ui.switcher.close();
            return false;
        }
    }
    true
}

/// The first press arms a stop of exactly this seat; a second press on the
/// same seat sends it. The seat never stopped is the interface's own.
fn stop_seat(ui: &mut Ui, backend: &Backend, seat: &crate::backend::stateengine::Seat) {
    let Some(project) = ui.stateengine.active_project.as_ref() else {
        return;
    };
    if !seat.activity.live() {
        ui.status = format!("{} is not running", seat.name);
        return;
    }
    if ui.stateengine.own_seat.as_deref() == Some(seat.id.as_str()) {
        ui.status = "This interface does not stop its own seat".into();
        return;
    }
    let target = crate::subagents::seats::ArmedStop {
        project_id: project.id.clone(),
        seat_id: seat.id.clone(),
    };
    if ui.switcher.armed() != Some(&target) {
        ui.switcher.arm(target);
        ui.status = format!("Stop {}? Press x again to confirm · esc cancel", seat.name);
        return;
    }
    ui.switcher.disarm();
    let request = crate::backend::stateengine::StateEngineRequest::StopSeat {
        project_id: target.project_id,
        agent_id: target.seat_id,
    };
    ui.status = match send(backend, Command::StateEngine(request)) {
        Ok(()) => format!("Stopping {}…", seat.name),
        Err(error) => error.to_string(),
    };
}
