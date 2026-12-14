//! Viewing a StateEngine seat in place of the local conversation: opening
//! and closing the view, and sending the drafts typed while it is open.
use crate::backend::stateengine::{Seat, StateEngineRequest, SEND_QUEUE};
use crate::backend::{send, Backend, Command};
use crate::subagents::seat_view::{Pending, SeatView};
use crate::transcript::markdown::literal;
use crate::ui::Ui;

/// Open `seat`'s conversation in place of the local one.
pub fn open(ui: &mut Ui, backend: &Backend, seat: &Seat) {
    let Some(project) = ui.workspace.stateengine.active_project.as_ref() else {
        return;
    };
    let view = SeatView::new(
        project.id.clone(),
        seat,
        ui.input.recall.selected().cloned(),
    );
    let request = StateEngineRequest::ViewSeat {
        project_id: view.project_id.clone(),
        agent_id: view.agent_id.clone(),
    };
    match send(backend, Command::StateEngine(request)) {
        Ok(()) => {
            ui.switcher.viewing_seat = Some(view.agent_id.clone());
            ui.workspace.edit().seat_view = Some(view);
        }
        Err(error) => ui.status = error.to_string(),
    }
}

/// Return to the local conversation; `true` when a seat was being viewed.
pub fn close(ui: &mut Ui, backend: &Backend) -> bool {
    ui.switcher.viewing_seat = None;
    if ui.workspace.edit().seat_view.take().is_none() {
        return false;
    }
    if let Err(error) = send(
        backend,
        Command::StateEngine(StateEngineRequest::CloseSeatView),
    ) {
        ui.status = error.to_string();
    }
    true
}

/// Close the seat view once the local session under it is no longer shown.
pub fn follow_session(ui: &mut Ui, backend: &Backend) {
    if ui
        .workspace
        .seat_view
        .as_ref()
        .is_some_and(|view| view.session.as_ref() != ui.input.recall.selected())
    {
        close(ui, backend);
    }
}

/// Refuse a slash command typed while a seat is viewed: it would act on the
/// hidden local session. `true` when `text` was one; the draft stays.
pub fn refuse_command(ui: &mut Ui, text: &str) -> bool {
    let Some(command) = text
        .trim_start()
        .strip_prefix('/')
        .map(|rest| rest.split_whitespace().next().unwrap_or_default())
    else {
        return false;
    };
    if ui.workspace.seat_view.is_none() {
        return false;
    }
    let active = ui.session.active_agent_name();
    let lead = crate::subagents::lead_name(&ui.session.agents, active.as_deref());
    ui.status = format!(
        "Press Esc to return to {lead} before running /{}; draft kept",
        literal(command)
    );
    true
}

/// Send a submitted draft to the viewed seat. Empty drafts stay put, and so
/// does any draft that cannot be queued.
pub fn submit(ui: &mut Ui, backend: &Backend, text: &str) {
    let Some(view) = &ui.workspace.seat_view else {
        return;
    };
    if text.trim().is_empty() {
        return;
    }
    if ui.workspace.seat_outbox.pending.len() >= SEND_QUEUE {
        ui.status = format!(
            "{} messages to seats are still sending; draft kept",
            ui.workspace.seat_outbox.pending.len()
        );
        return;
    }
    if text.len() > grapt_cli::stateengine_runtime::INPUT_BYTES {
        ui.status = format!(
            "A message to a seat is limited to {} KiB",
            grapt_cli::stateengine_runtime::INPUT_BYTES / 1024
        );
        return;
    }
    let send_id = ui.workspace.seat_outbox.next;
    let request = StateEngineRequest::SendSeatMessage {
        send_id,
        project_id: view.project_id.clone(),
        agent_id: view.agent_id.clone(),
        text: text.to_owned(),
    };
    let pending = Pending {
        agent_id: view.agent_id.clone(),
        name: view.name.clone(),
        text: text.to_owned(),
    };
    match send(backend, Command::StateEngine(request)) {
        Ok(()) => {
            ui.status = format!("Sending to {}…", pending.name);
            ui.workspace.edit().seat_outbox.next = send_id.wrapping_add(1);
            ui.workspace
                .edit()
                .seat_outbox
                .pending
                .insert(send_id, pending);
            ui.input.replace_draft_if_unchanged(text, "");
        }
        Err(error) => ui.status = format!("{error}; draft kept"),
    }
}
