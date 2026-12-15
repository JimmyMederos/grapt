//! UI/Backend controller operations layered strictly above `ui` and `backend`.

pub mod clipboard;
pub mod crew;
pub mod followups;
pub mod keybindings;
pub mod launch;
pub mod paste;
pub mod projects {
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
}
pub mod quit;
pub mod seat_view;
pub mod sending;
pub mod sessions;
pub mod settings;
pub mod slash {
    /// Ordinary drafts do not need the workspace command catalog. Request it
    /// once each time slash input opens, including paste and recall. This
    /// also rescans files when native filesystem watching is unavailable.
    pub fn request_catalog(
        completion: &mut crate::slash::Completion,
        text: &str,
        backend: &crate::backend::Backend,
    ) -> Result<(), crate::backend::SendError> {
        let text = text.trim_start();
        let opening = text.starts_with('/')
            && !text.starts_with("//")
            && completion.dismissed.as_deref() != text.strip_prefix('/');
        if !opening {
            completion.requested = false;
        }
        if !completion.requested && opening {
            crate::backend::send(backend, crate::backend::Command::Commands)?;
            completion.requested = true;
        }
        Ok(())
    }
}
pub mod usage {
    //! The usage hub's operations: a reply's own request details, opened from
    //! its footer's cached share, and the history read each opening asks for.
    use crate::ui::{ActiveModal, Ui};

    /// Open F4's Cache tab on the reply the transcript just had chosen, if any:
    /// that reply's own request as recorded, pinned to its message, never a
    /// later request's.
    pub fn open(ui: &mut Ui) {
        let Some(footer) = ui.transcript.take_opened_reply() else {
            return;
        };
        ui.modal = Some(ActiveModal::Usage(crate::usage::Pane::reply(
            footer.message.clone(),
        )));
    }

    /// Ask once for the recorded usage each time the hub opens, and forget the
    /// answer's standing once it closes, so the next opening reads afresh. True
    /// when what the hub shows changed.
    pub(crate) fn request_history(ui: &mut Ui, backend: &crate::backend::Backend) -> bool {
        let open = matches!(ui.modal, Some(ActiveModal::Usage(_)));
        ui.usage.update(|usage| {
            usage.follow_hub(open, || {
                crate::backend::send(backend, crate::backend::Command::UsageDays)
            })
        })
    }
}
pub mod views;
