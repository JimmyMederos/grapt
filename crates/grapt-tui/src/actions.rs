//! Fixed native actions own their displayed bindings and key dispatch together.
pub use crate::action_spec::{canonical, command_name, key, slash, Action, Spec, ALIASES, SPECS};
use crate::{
    backend::{send, Backend, Command},
    ui::{self, Ui},
};

pub fn reason(action: Action, ui: &Ui) -> Option<&'static str> {
    match action {
        Action::SessionSlot(slot) if ui.session_pins.slot(slot).is_none() => {
            Some("Pin a session to fill this slot")
        }
        Action::Models | Action::Agents if ui.pending.is_some() => {
            Some("Wait for the submitted prompt")
        }
        Action::Models | Action::Agents if !ui.launch.readiness.attached() => {
            Some("Wait for session setup")
        }
        Action::Questions if ui.forms.count() == 0 => Some("No outstanding questions"),
        _ => None,
    }
}
pub fn names(spec: &Spec) -> String {
    let mut names = spec
        .slash
        .into_iter()
        .map(|s| format!("/{s}"))
        .collect::<Vec<_>>();
    if spec.action == Action::Models {
        names.push("/effort".into());
    }
    names.extend(
        ALIASES
            .iter()
            .filter(|(_, target)| {
                spec.slash == Some(*target)
                    || (spec.action == Action::Models && *target == "effort")
            })
            .map(|(alias, _)| format!("/{alias}")),
    );
    names.join(" ")
}
pub fn group(action: Action) -> &'static str {
    match action {
        Action::Sessions | Action::SessionSlot(_) | Action::Usage | Action::Questions => "Session",
        Action::Models | Action::Agents => "Agent",
        Action::Connect => "Integrations",
        _ => "System",
    }
}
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
            ui.status = error;
            false
        }
    }
}

pub fn run(action: Action, ui: &mut Ui, backend: &Backend) -> Result<bool, String> {
    if let Some(reason) = reason(action, ui) {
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
                ui.status = error;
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
            ui.connect.open(ui.directory.as_deref());
        }
        Action::Sessions => {
            ui.modal = Some(ui::ActiveModal::Sessions(crate::sessions::Picker::new(
                &ui.agents,
            )))
        }
        Action::Settings => {
            ui.modal = Some(ui::ActiveModal::Settings(crate::settings::Picker::default()))
        }
        Action::SessionSlot(slot) => {
            if let Some(id) = ui.session_pins.slot(slot).cloned() {
                crate::ui_ops::views::select_view(ui, backend, id)?;
            }
        }
        Action::Models => {
            send(backend, Command::Models)?;
            ui.modal = Some(ui::ActiveModal::Models(crate::models::Picker::default()));
        }
        Action::Agents => send(backend, Command::Roster)?,
        Action::Usage => ui.modal = Some(ui::ActiveModal::Usage(crate::usage::Pane::default())),
        Action::Theme => ui.palette = crate::transcript::palette::Palette::new(!ui.palette.light),
        Action::Questions => {
            let focused = !ui.forms.focused;
            dismiss_views(ui);
            ui.forms.focused = focused;
        }
        Action::Help => {
            ui.modal = Some(ui::ActiveModal::Command {
                pane: crate::command_pane::Pane::new(crate::backend::commands::help_lines_for(
                    &ui.bindings,
                )),
                mcp: None,
            })
        }
        Action::Quit => return Ok(true),
    }
    Ok(false)
}
pub fn dismiss_views(ui: &mut Ui) {
    ui.modal = None;
    ui.forms.focused = false;
}
pub fn stage(command: &str, ui: &mut Ui) {
    if !ui::draft(ui).is_empty() || ui.images.len() > 0 {
        ui.status = "Keep or clear the current draft before inserting a command".into();
        return;
    }
    ui.composer.insert_str(command);
    ui.recall.edited();
    ui.status = "Command inserted. Edit arguments, then Enter to run.".into();
}
