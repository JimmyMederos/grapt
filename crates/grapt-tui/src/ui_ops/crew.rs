//! Perform one Agents-hub action on exactly the helper it names. Each is
//! checked again against the live roster and the client's asks: a helper that
//! left, or a request that moved on, gets a notice and nothing is sent.
use crate::backend::{send, stateengine::StateEngineRequest, Backend, Command};
use crate::crew::roster::{Key, Roster};
use crate::crew::{Act, Pane};
use crate::ui::{ActiveModal, Ui};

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
                    crate::ui_ops::subagents::perform(
                        ui,
                        backend,
                        crate::subagents::Action::View(id),
                    );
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
