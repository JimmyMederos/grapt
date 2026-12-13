use crate::backend::{send, Backend, Command};
use crate::launch::Readiness;
use crate::ui::{draft, Ui};

/// Input is drained before this call. Consume intent before enqueueing the
/// existing submission command, including when the bounded command queue refuses.
pub fn finish(ui: &mut Ui, backend: &Backend) -> bool {
    if !ui.launch.painted || ui.launch.readiness != Readiness::Ready || ui.launch.intent.is_none() {
        return false;
    }
    let Some(text) = ui.launch.intent.take() else {
        return false;
    };
    if ui.permissions.permission.is_some()
        || matches!(
            ui.modal,
            Some(
                crate::ui::ActiveModal::Sessions(_)
                    | crate::ui::ActiveModal::Models(_)
                    | crate::ui::ActiveModal::Checkpoints(_)
                    | crate::ui::ActiveModal::Usage(_)
                    | crate::ui::ActiveModal::Crew(_)
                    | crate::ui::ActiveModal::Command { .. }
            )
        )
        || ui.input.recall.searching()
        || ui.input.pending.is_some()
        || ui.session.history.browsing
        || !draft(ui).is_empty()
    {
        return false;
    }
    // Prepared input never occupies the human editor; take() prevents every replay.
    match send(backend, Command::StartupPrompt(text.clone())) {
        Ok(()) => {
            ui.input.pending = Some(text);
            ui.status = "Submitting seat startup prompt".into();
        }
        Err(error) => ui.status = error.to_string(),
    }
    true
}
