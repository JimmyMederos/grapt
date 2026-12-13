//! Fixed native actions own their displayed bindings and key dispatch together.
pub use crate::action_spec::{canonical, command_name, key, slash, Action, ALIASES, SPECS};
use crate::{
    backend::{send, Backend, Command, SendError},
    ui::{self, Ui},
};

pub fn help(bindings: &crate::keybindings::Bindings) -> Vec<String> {
    let mut rows = vec!["ACTIONS AND SHORTCUTS".into()];
    rows.extend(SPECS.iter().map(|s| {
        let command = s.slash.map(|name| format!("/{name}")).unwrap_or_default();
        format!(
            "{}{}{} — {}",
            bindings.label(s.action),
            if !command.is_empty() { " · " } else { "" },
            command,
            s.title
        )
    }));
    rows.push("Slash aliases:".into());
    rows.extend(
        ALIASES
            .iter()
            .map(|(alias, target)| format!("/{alias} → /{target}")),
    );
    rows.push(format!(
        "{} shows actions available in the current session; type to search.",
        bindings.label(Action::Palette)
    ));
    rows
}
/// A shortcut reports admission failures without handing terminal ownership away.
pub fn activate(action: Action, ui: &mut Ui, backend: &Backend) -> bool {
    match run(action, ui, backend) {
        Ok(exit) => exit,
        Err(error) => {
            ui.status = error.to_string();
            false
        }
    }
}

pub fn run(action: Action, ui: &mut Ui, backend: &Backend) -> Result<bool, SendError> {
    if let Some(reason) = ui.action_unavailable(action) {
        ui.status = reason.into();
        return Ok(false);
    }
    if !matches!(
        action,
        Action::Palette | Action::Questions | Action::Theme | Action::Connect
    ) {
        dismiss_views(ui);
    }
    match action {
        Action::Palette => {
            ui.clipboard.reset();
            ui.modal = Some(ui::ActiveModal::Palette(
                crate::command_palette::Picker::default(),
            ));
            if let Err(error) = send(backend, Command::Commands) {
                ui.status = error.to_string();
            }
        }
        Action::Connect => {
            ui.chords.cancel();
            // The connect screen replaces the palette search, but an
            // informational pane stays open underneath it, as before.
            if matches!(ui.modal, Some(ui::ActiveModal::Palette(_))) {
                ui.modal = None;
            }
            ui.clipboard.reset();
            ui.connect.open(ui.workspace.directory.as_deref());
        }
        Action::Projects => {
            send(
                backend,
                Command::StateEngine(crate::backend::stateengine::StateEngineRequest::Refresh),
            )?;
            ui.modal = Some(ui::ActiveModal::Projects(crate::projects::Picker::default()));
        }
        Action::Sessions => {
            ui.modal = Some(ui::ActiveModal::Sessions(crate::sessions::Picker::new(
                &ui.session.agents,
            )))
        }
        Action::Settings => {
            ui.modal = Some(ui::ActiveModal::Settings(crate::settings::Picker::default()))
        }
        Action::SessionSlot(slot) => {
            if let Some(id) = ui.session.session_pins.slot(slot).cloned() {
                crate::ui_ops::views::select_view(ui, backend, id)?;
            }
        }
        Action::Models => {
            send(backend, Command::Models)?;
            ui.modal = Some(ui::ActiveModal::Models(crate::models::Picker::default()));
        }
        Action::Agents => send(backend, Command::Roster)?,
        Action::Checkpoints => {
            ui.modal = Some(ui::ActiveModal::Checkpoints(
                crate::checkpoints::Picker::new(ui.transcript.checkpoint_prompts()),
            ))
        }
        Action::Usage => ui.modal = Some(ui::ActiveModal::Usage(crate::usage::Pane::default())),
        Action::Report(tab) => ui.modal = Some(ui::ActiveModal::Usage(crate::usage::Pane::at(tab))),
        Action::Theme => ui.palette = crate::transcript::palette::Palette::new(!ui.palette.light),
        Action::Questions => {
            let focused = !ui.forms.focused;
            dismiss_views(ui);
            ui.forms.focused = focused;
        }
        Action::Help => ui.modal = Some(ui::ActiveModal::Shortcuts(crate::shortcuts::Pane)),
        Action::Editor => ui.input.editor_requested = true,
        Action::Vim => toggle_vim(ui),
        Action::Quit => return Ok(true),
    }
    Ok(false)
}
/// Persist the other input mode, then use it; a failed save changes nothing.
fn toggle_vim(ui: &mut Ui) {
    let mut values = ui.preferences.values;
    values.input_mode = values.input_mode.toggled();
    ui.status = match ui.preferences.save(values) {
        Ok(()) => {
            ui.input.vim.reset(&mut ui.input.composer);
            match values.input_mode {
                crate::settings::InputMode::Vim => {
                    "Vim keys on · Esc for Normal mode · /vim turns them off"
                }
                crate::settings::InputMode::Standard => "Vim keys off",
            }
            .into()
        }
        Err(error) => error.to_string(),
    };
}
pub fn dismiss_views(ui: &mut Ui) {
    ui.modal = None;
    ui.forms.focused = false;
}
pub fn stage(command: &str, ui: &mut Ui) {
    if !ui::draft(ui).is_empty() || ui.input.images.len() > 0 {
        ui.status = "Keep or clear the current draft before inserting a command".into();
        return;
    }
    ui.input.composer.insert_str(command);
    ui.input.recall.edited();
    ui.status = "Command inserted. Edit arguments, then Enter to run.".into();
}
