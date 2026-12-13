use crate::keybindings::Context;
use crate::ui::{ActiveModal, Ui};

pub fn context(ui: &Ui) -> Context {
    if ui.permissions.permission.is_some() || ui.connect.visible() {
        return Context::Exclusive;
    }
    if let Some(modal) = &ui.modal {
        return match modal {
            // The chooser owns every key: its letters pick and confirm.
            // The project filter takes every typed key.
            // The Agents hub's search takes every typed key.
            ActiveModal::Settings(_)
            | ActiveModal::Checkpoints(_)
            | ActiveModal::Projects(_)
            | ActiveModal::Crew(_) => Context::Exclusive,
            ActiveModal::Palette(_) => Context::Palette,
            ActiveModal::Grants(_) => Context::Grants,
            ActiveModal::Models(_) => Context::Models,
            ActiveModal::Sessions(picker) if picker.editing() => Context::Exclusive,
            ActiveModal::Sessions(_) => Context::Sessions,
            ActiveModal::Command { .. }
            | ActiveModal::Usage(_)
            | ActiveModal::Agents(_)
            | ActiveModal::Shortcuts(_) => Context::Overlay,
        };
    }
    if ui.forms.focused {
        Context::Questions
    } else if ui.input.recall.searching() {
        Context::Recall
    } else {
        Context::Main
    }
}
