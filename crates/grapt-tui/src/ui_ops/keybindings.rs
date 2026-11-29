use crate::keybindings::Context;
use crate::ui::Ui;

pub fn context(ui: &Ui) -> Context {
    if ui.permission.is_some() || ui.connect.visible() || ui.settings.is_some() {
        Context::Exclusive
    } else if ui.command_palette.is_some() {
        Context::Palette
    } else if ui.grants_pane.is_some() {
        Context::Grants
    } else if ui.models.is_some() {
        Context::Models
    } else if let Some(picker) = &ui.picker {
        if picker.editing() {
            Context::Exclusive
        } else {
            Context::Sessions
        }
    } else if ui.command_pane.is_some() || ui.usage_pane.is_some() || ui.agent_picker.is_some() {
        Context::Overlay
    } else if ui.forms.focused {
        Context::Questions
    } else if ui.recall.searching() {
        Context::Recall
    } else {
        Context::Main
    }
}
