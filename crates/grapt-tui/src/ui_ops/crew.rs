//! The Agents hub and agent switching. A hub action is performed on exactly
//! the helper it names, checked again against the live roster and the
//! client's asks: a helper that left, or a request that moved on, gets a
//! notice and nothing is sent. Agent keys and clicks switch between the lead
//! and its helpers, or open the hub.
use crate::backend::{send, stateengine::StateEngineRequest, Backend, Command};
use crate::crew::roster::{Key, Roster};
use crate::crew::{Act, Pane};
use crate::subagents::{family, Action};
use crate::ui::{ActiveModal, Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Route a key to the open hub; `Some` when it owned the key.
pub fn key(key: crossterm::event::KeyEvent, ui: &mut Ui, backend: &Backend) -> Option<bool> {
    let Some(ActiveModal::Crew(mut pane)) = ui
        .modal
        .take_if(|modal| matches!(modal, ActiveModal::Crew(_)))
    else {
        return None;
    };
    pane.refresh(Roster::of(ui));
    match pane.key(key) {
        crate::crew::Outcome::Close => {}
        crate::crew::Outcome::Kept => ui.modal = Some(ActiveModal::Crew(pane)),
        crate::crew::Outcome::Act(act) => {
            ui.modal = Some(ActiveModal::Crew(pane));
            let notice = perform(act, ui, backend);
            if let Some(ActiveModal::Crew(pane)) = &mut ui.modal {
                pane.notice = notice;
            }
        }
    }
    Some(false)
}

/// Open the hub on `view`, keeping nothing of a previous opening.
pub fn open(ui: &mut Ui, view: crate::crew::View) {
    let mut pane = Pane::at(view);
    pane.refresh(Roster::of(ui));
    ui.modal = Some(ActiveModal::Crew(Box::new(pane)));
}

/// What became of the action, for the hub's notice line.
pub fn perform(act: Act, ui: &mut Ui, backend: &Backend) -> Option<String> {
    let roster = Roster::of(ui);
    let gone = || Some("That helper is no longer listed; nothing was sent.".to_owned());
    match act {
        Act::Open(key) => {
            roster.find(&key)?;
            match key {
                Key::Local(id) => {
                    ui.modal = None;
                    perform_agent_action(ui, backend, crate::subagents::Action::View(id));
                    None
                }
                Key::Seat(id) => {
                    let seat = crate::subagents::seats::shown(&ui.workspace.stateengine)
                        .into_iter()
                        .find(|seat| seat.id == id)?;
                    ui.modal = None;
                    crate::subagents::seat_view::open(ui, backend, &seat);
                    None
                }
            }
        }
        Act::Reply {
            session,
            request,
            choice,
        } => {
            let Some(ask) = ui
                .permissions
                .asks
                .iter()
                .find(|ask| ask.live && ask.session_id == session && ask.request_id == request)
                .cloned()
            else {
                return Some("That request is no longer pending; nothing was sent.".into());
            };
            let name = roster
                .find(&Key::Local(session))
                .map_or_else(|| "the helper".to_owned(), |m| m.name.clone());
            Some(match send(backend, Command::Reply(ask, choice)) {
                Ok(()) => format!("Sent your answer to {name}."),
                Err(error) => error.to_string(),
            })
        }
        Act::Stop(key) => {
            let Some(member) = roster.find(&key).filter(|m| crate::crew::stoppable(m)) else {
                return gone();
            };
            let name = member.name.clone();
            let sent = match key {
                Key::Local(id) => send(backend, Command::InterruptSession(id)),
                Key::Seat(id) => {
                    let Some(project) = ui.workspace.stateengine.active_project.as_ref() else {
                        return Some("No StateEngine project is active; nothing was sent.".into());
                    };
                    send(
                        backend,
                        Command::StateEngine(StateEngineRequest::StopSeat {
                            project_id: project.id.clone(),
                            agent_id: id,
                        }),
                    )
                }
            };
            Some(match sent {
                Ok(()) => format!("Stopping {name}…"),
                Err(error) => error.to_string(),
            })
        }
    }
}

/// The one action path for keys and mouse clicks.
pub fn perform_agent_action(ui: &mut Ui, backend: &Backend, action: Action) {
    let result = match action {
        Action::View(id) => {
            // Choosing a local agent leaves a viewed seat for it.
            crate::subagents::seat_view::close(ui, backend);
            crate::ui_ops::views::select_view(ui, backend, id)
        }
        Action::Hub => {
            open(ui, crate::crew::View::All);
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
pub fn agent_key(key: KeyEvent, ui: &mut Ui, backend: &Backend) -> bool {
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
        perform_agent_action(ui, backend, Action::View(all[next].row.id.clone()));
        return true;
    }

    if key.code == KeyCode::Down && alt {
        if all.len() > 1 || !seats.is_empty() {
            perform_agent_action(ui, backend, Action::Hub);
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
            perform_agent_action(ui, backend, Action::View(lead.row.id.clone()));
        }
        return true;
    }
    false
}
