use crate::settings::{Notice, Picker, Setting};
use crate::transcript::palette::Palette;
use crate::ui::{ActiveModal, Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub fn key(key: KeyEvent, ui: &mut Ui) {
    let Some(ActiveModal::Settings(mut picker)) = ui.modal.take() else {
        return;
    };
    if edit(key, &mut picker, ui) {
        ui.modal = Some(ActiveModal::Settings(picker));
    }
}

/// Search, move through and change settings, saving each change through the
/// preferences file; `false` when the key leaves the list (`Esc`).
pub fn edit(key: KeyEvent, picker: &mut Picker, ui: &mut Ui) -> bool {
    match key.code {
        KeyCode::Esc => return false,
        KeyCode::Up => picker.cursor = picker.cursor.saturating_sub(1),
        KeyCode::Down => {
            picker.cursor = (picker.cursor + 1).min(picker.entries().len().saturating_sub(1))
        }
        KeyCode::Home => picker.cursor = 0,
        KeyCode::End => picker.cursor = picker.entries().len().saturating_sub(1),
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
            picker.query.clear();
            picker.cursor = 0;
        }
        KeyCode::Enter | KeyCode::Left | KeyCode::Right if key.modifiers.is_empty() => {
            if let Some(setting) = picker.entries().get(picker.cursor) {
                let mut values = ui.preferences.values;
                if matches!(setting, Setting::Theme) {
                    values.light = ui.palette.light;
                }
                setting.change(&mut values, key.code == KeyCode::Left);
                match ui.preferences.save(values) {
                    Ok(()) => {
                        match setting {
                            Setting::Theme => ui.palette = Palette::new(values.light),
                            Setting::Input => ui.input.vim.reset(&mut ui.input.composer),
                            Setting::Notifications | Setting::Copy | Setting::Wheel => {}
                        }
                        picker.notice = Some(Notice::Saved(setting.title()));
                    }
                    Err(error) => {
                        picker.notice = Some(Notice::Failed(
                            crate::transcript::markdown::literal(&error.to_string()).into_owned(),
                        ))
                    }
                }
            }
        }
        KeyCode::Backspace => {
            picker.query.pop();
            picker.cursor = 0;
        }
        KeyCode::Char(ch)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            picker.paste(&ch.to_string())
        }
        _ => {}
    }
    true
}
