use crate::ui::{draft, Ui};

pub(crate) fn paste(text: &str, ui: &mut Ui) -> bool {
    // A permission ask or the connect screen draws over any modal, so a
    // paste never reaches a search hidden beneath them.
    if ui.permissions.permission.is_none() && !ui.connect.visible() {
        if let Some(crate::ui::ActiveModal::Settings(picker)) = &mut ui.modal {
            picker.paste(text);
            return false;
        }
        if let Some(crate::ui::ActiveModal::Palette(picker)) = &mut ui.modal {
            picker.paste(text);
            return false;
        }
    }
    if ui.connect.visible() && ui.permissions.permission.is_none() {
        ui.connect.paste(text);
        return false;
    }
    ui.transcript.clear_tool_focus();
    ui.launch.cancel();
    ui.notices.update(crate::ui::Notices::dismiss);
    if ui.permissions.permission.is_some()
        || matches!(
            ui.modal,
            Some(
                crate::ui::ActiveModal::Usage(_)
                    | crate::ui::ActiveModal::Crew(_)
                    | crate::ui::ActiveModal::Command { .. }
                    | crate::ui::ActiveModal::Grants(_)
                    | crate::ui::ActiveModal::Agents(_)
                    | crate::ui::ActiveModal::Checkpoints(_)
                    | crate::ui::ActiveModal::Shortcuts(_)
            )
        )
    {
        return false;
    }
    if let Some(crate::ui::ActiveModal::Models(picker)) = &mut ui.modal {
        if !picker.pending && !picker.insert(text) {
            ui.status = "Model search is too long".into();
        }
        return false;
    }
    if let Some(crate::ui::ActiveModal::Projects(picker)) = &mut ui.modal {
        picker.insert(text);
        return false;
    }
    if let Some(crate::ui::ActiveModal::Sessions(picker)) = &mut ui.modal {
        if !picker.insert(text, &ui.session.agents, &ui.session.session_pins) {
            ui.status = "Session search is too long".into();
        }
        return false;
    }
    if ui.forms.focused {
        ui.forms.paste(text);
        return false;
    }
    if ui.input.recall.searching() {
        ui.input.recall.paste(text, &mut ui.input.composer);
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
    let current = draft(ui);
    let expanded_len = ui.input.pastes.expanded_len(&current);
    let clean = crate::paste_fold::strip_sentinels(text);
    if expanded_len.saturating_add(clean.len()) <= crate::transcript::prompt::MAX_DRAFT {
        if let Some(chip) = ui.input.pastes.try_fold(&clean) {
            ui.input.composer.insert_str(chip);
        } else {
            ui.input.composer.insert_str(clean);
        }
        ui.input.recall.edited();
        true
    } else {
        ui.status = "Draft exceeds 64 KiB; paste refused".into();
        false
    }
}
