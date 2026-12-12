//! Choosing a project in the `/projects` picker.
use crate::backend::{send, Backend, Command};
use crate::projects::Choice;
use crate::ui::Ui;

/// Open a new session in the chosen project through the same path as
/// `/worktree open`, or say why nothing opened.
pub fn open(ui: &mut Ui, backend: &Backend, choice: Option<Choice>) {
    let Some(choice) = choice else {
        return;
    };
    ui.modal = None;
    ui.status = match choice {
        Choice::Current(name) => format!("This workspace is already in {name}"),
        Choice::Unrooted(name) => {
            format!("StateEngine does not know where {name} lives; run se status to check it")
        }
        Choice::Open { name, root } => {
            let quoted = match serde_json::to_string(&root) {
                Ok(quoted) => quoted,
                Err(error) => return ui.status = error.to_string(),
            };
            match send(backend, Command::Submit(format!("/worktree open {quoted}"))) {
                Ok(()) => format!("Opening a session in {name}…"),
                Err(error) => error.to_string(),
            }
        }
    };
}
