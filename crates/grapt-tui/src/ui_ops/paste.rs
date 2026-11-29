use crate::ui::{draft, Ui};

pub(crate) fn paste(text: &str, ui: &mut Ui) -> bool {
    if ui.permission.is_none() && !ui.connect.visible() {
        if let Some(picker) = &mut ui.settings {
            picker.paste(text);
            return false;
        }
    }
    if let Some(picker) = &mut ui.command_palette {
        picker.paste(text);
        return false;
    }
    if ui.connect.visible() && ui.permission.is_none() {
        ui.connect.paste(text);
        return false;
    }
    ui.transcript.clear_tool_focus();
    ui.launch.cancel();
    ui.command_notice = None;
    if ui.permission.is_some()
        || ui.usage_pane.is_some()
        || ui.command_pane.is_some()
        || ui.grants_pane.is_some()
        || ui.agent_picker.is_some()
    {
        return false;
    }
    if let Some(picker) = &mut ui.models {
        if !picker.pending && !picker.insert(text) {
            ui.status = "Model search is too long".into();
        }
        return false;
    }
    if let Some(picker) = &mut ui.picker {
        if !picker.insert(text, &ui.agents, &ui.session_pins) {
            ui.status = "Session search is too long".into();
        }
        return false;
    }
    if ui.forms.focused {
        ui.forms.paste(text);
        return false;
    }
    if ui.recall.searching() {
        ui.recall.paste(text, &mut ui.composer);
        return false;
    }
    if let Some(path) = crate::images::pasted_path(text) {
        ui.clipboard.request(crate::clipboard::Action::PastedPath {
            path,
            text: text.into(),
        });
        ui.status = "Reading image…".into();
        return true;
    }
    insert_paste(text, ui)
}

pub(crate) fn insert_paste(text: &str, ui: &mut Ui) -> bool {
    if draft(ui).len().saturating_add(text.len()) <= grapt_tui_transcript::prompt::MAX_DRAFT {
        ui.composer.insert_str(text);
        ui.recall.edited();
        true
    } else {
        ui.status = "Draft exceeds 64 KiB; paste refused".into();
        false
    }
}
